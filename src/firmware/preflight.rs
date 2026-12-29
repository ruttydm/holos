//! Automated Linux / Asahi pre-flight safety checks and verified official-browser handoff.

use crate::firmware::{
    CheckResult, CheckSeverity, FIRMWARE_SCHEMA_VERSION, FirmwareStatusReport, FirmwareSupport,
    SafetyCheck, XrealFirmwareSpec, maintenance,
};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

/// Allowlisted official vendor HTTPS origins that `holos firmware open` is permitted to launch.
const ALLOWED_UPDATER_PREFIXES: &[&str] = &[
    "https://www.xreal.com/ota",
    "https://www.xreal.com/support",
    "https://www.viture.com/en-US/firmware/update",
    "https://ota.rayneo.com/",
    "https://global.rokid.com/pages/faq",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub schema: u32,
    pub phase: String,
    pub eligible: bool,
    pub ready: bool,
    pub provider: String,
    pub host_advisory: Option<String>,
    pub browser_binary: Option<String>,
    pub internal_monitor: Option<String>,
    pub checks: Vec<SafetyCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenUpdaterReport {
    pub schema: u32,
    pub session_id: String,
    pub url: String,
    pub browser: String,
    pub target_monitor: Option<String>,
    pub monitor_verified: bool,
    pub message: String,
}

/// Execute the full non-destructive pre-flight safety matrix for the connected glasses.
pub async fn run_preflight(
    status: &FirmwareStatusReport,
    sock_path: &Path,
) -> PreflightReport {
    let mut checks = Vec::new();
    let provider = status.support.provider_id().to_string();

    // 1. Device identity & eligibility
    let spec_opt = match &status.support {
        FirmwareSupport::GuidedWebHid { spec, .. } if status.device_count == 1 => {
            if status.bootloader_detected {
                checks.push(SafetyCheck {
                    id: "device.identity".into(),
                    title: "Device identity".into(),
                    severity: CheckSeverity::Warn,
                    result: CheckResult::Warn,
                    message: format!(
                        "{} detected in U-Boot bootloader mode ({}:{}). Recovery flow applies.",
                        spec.model, spec.vendor_id, spec.bootloader_pid
                    ),
                    remediation: Some("Use the official XREAL recovery portal to restore firmware.".into()),
                    action: None,
                });
            } else {
                checks.push(SafetyCheck {
                    id: "device.identity".into(),
                    title: "Device identity".into(),
                    severity: CheckSeverity::Block,
                    result: CheckResult::Pass,
                    message: format!(
                        "{} · {} ({}:{} on USB {})",
                        spec.model,
                        status.hw_version.as_deref().unwrap_or(&spec.expected_hw_version),
                        spec.vendor_id,
                        spec.runtime_pid,
                        status.usb_path.as_deref().unwrap_or("?")
                    ),
                    remediation: None,
                    action: None,
                });
            }
            Some(spec.clone())
        }
        _ if status.device_count > 1 => {
            checks.push(SafetyCheck {
                id: "device.identity".into(),
                title: "Device identity".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Fail,
                message: format!(
                    "{} AR glasses are attached simultaneously. Disconnect extra pairs first.",
                    status.device_count
                ),
                remediation: Some("Leave only the single pair you intend to update connected.".into()),
                action: None,
            });
            None
        }
        _ if !status.connected => {
            checks.push(SafetyCheck {
                id: "device.identity".into(),
                title: "Device identity".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Fail,
                message: "No supported AR glasses are currently connected.".into(),
                remediation: Some("Connect the glasses directly to a host USB-C data port.".into()),
                action: None,
            });
            None
        }
        FirmwareSupport::VendorInstructions { label, url, summary, .. } => {
            checks.push(SafetyCheck {
                id: "device.identity".into(),
                title: "Device eligibility".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Fail,
                message: format!("Guided OTA is not enabled for this model. {summary}"),
                remediation: Some(format!("Open {label}: {url}")),
                action: None,
            });
            None
        }
        FirmwareSupport::Unsupported => {
            checks.push(SafetyCheck {
                id: "device.identity".into(),
                title: "Device eligibility".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Fail,
                message: "Attached device does not match a validated guided firmware profile.".into(),
                remediation: None,
                action: None,
            });
            None
        }
        FirmwareSupport::GuidedWebHid { .. } => None,
    };

    // 2. Host platform & Asahi Type-C kernel health
    let (host_advisory, host_check) = check_host_platform().await;
    checks.push(host_check);

    // 3. AC power & battery reserve
    checks.push(check_power_supply(Path::new("/sys/class/power_supply")));

    // 4. Internal display active (eDP-*)
    let (internal_monitor, display_check) = check_internal_display().await;
    checks.push(display_check);

    // 5. Unlocked session & open lid
    checks.push(check_session_and_lid().await);

    // 6. Native non-sandboxed Chromium WebHID browser
    let (browser_binary, browser_check) = check_webhid_browser();
    checks.push(browser_check);

    // 7 & 8. Runtime HID interface access (Usage Page 0xFF00) + bootloader udev rule (< 73)
    if let Some(ref spec) = spec_opt {
        checks.push(check_runtime_hid_access(
            spec,
            status.bootloader_detected,
            Path::new("/sys/bus/hid/devices"),
        ));
        checks.push(check_bootloader_udev_rule(
            spec,
            &[
                Path::new("/etc/udev/rules.d"),
                Path::new("/usr/lib/udev/rules.d"),
            ],
        ));
    }

    // 9. Glasses 2D input mode & UAC audio baseline (only when in runtime mode & not already quiesced)
    if spec_opt.is_some() && !status.bootloader_detected {
        checks.push(check_glasses_mode_and_audio(status));
    }

    // 10. Conflicting applications (Holofact viewer / stereo test)
    checks.push(check_conflicting_apps());

    // 11. Daemon maintenance protocol support
    checks.push(check_daemon_maintenance(sock_path).await);

    // 12. systemd-inhibit availability
    checks.push(check_systemd_inhibit());

    let eligible = spec_opt.is_some();
    let ready = eligible && !checks.iter().any(SafetyCheck::is_blocking_failure);
    let phase = if !eligible {
        "unsupported"
    } else if ready {
        "ready"
    } else {
        "blocked"
    }
    .to_string();

    PreflightReport {
        schema: FIRMWARE_SCHEMA_VERSION,
        phase,
        eligible,
        ready,
        provider,
        host_advisory,
        browser_binary,
        internal_monitor,
        checks,
    }
}

async fn check_host_platform() -> (Option<String>, SafetyCheck) {
    let is_asahi = Path::new("/sys/class/power_supply/macsmc-ac").exists()
        || Path::new("/sys/class/power_supply/macsmc-battery").exists()
        || fs::read_to_string("/proc/device-tree/compatible")
            .ok()
            .is_some_and(|s| s.to_ascii_lowercase().contains("apple"));

    if !is_asahi {
        return (
            None,
            SafetyCheck {
                id: "host.platform".into(),
                title: "Linux host USB stack".into(),
                severity: CheckSeverity::Warn,
                result: CheckResult::Warn,
                message: "XREAL officially documents Windows and macOS Chrome (or Beam Pro) for web OTA. Linux WebHID is community-supported.".into(),
                remediation: Some("Use a direct USB-C data port (no unpowered hub).".into()),
                action: None,
            },
        );
    }

    let kernel_errors = scan_asahi_typec_journal().await;
    let advisory = Some(
        "Asahi Linux (Apple Silicon Type-C) is an experimental OTA host. XREAL officially recommends macOS/Windows Chrome or Beam Pro; keep a USB-A-to-USB-C data cable ready for recovery if needed.".into(),
    );
    let check = if kernel_errors.is_empty() {
        SafetyCheck {
            id: "host.platform".into(),
            title: "Asahi Linux host".into(),
            severity: CheckSeverity::Warn,
            result: CheckResult::Warn,
            message: "Asahi Linux is not vendor-certified by XREAL (no Type-C controller errors seen in this boot).".into(),
            remediation: Some(
                "macOS/Windows Chrome or Beam Pro is lower risk. If continuing here, connect directly and keep the laptop screen active.".into(),
            ),
            action: None,
        }
    } else {
        SafetyCheck {
            id: "host.platform".into(),
            title: "Asahi Linux Type-C warnings".into(),
            severity: CheckSeverity::Warn,
            result: CheckResult::Warn,
            message: format!(
                "Current boot logged {} Apple Type-C/USB controller warning(s) ({}).",
                kernel_errors.len(),
                kernel_errors[0]
            ),
            remediation: Some(
                "Reboot cleanly or perform the firmware update from macOS/Windows Chrome or Beam Pro instead.".into(),
            ),
            action: None,
        }
    };
    (advisory, check)
}

async fn scan_asahi_typec_journal() -> Vec<String> {
    let out = timeout(
        Duration::from_secs(2),
        Command::new("journalctl")
            .args(["-k", "-b", "0", "-n", "250", "--no-pager", "-o", "cat"])
            .output(),
    )
    .await;
    let Ok(Ok(out)) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_typec_journal_errors(&text)
}

pub fn parse_typec_journal_errors(log: &str) -> Vec<String> {
    log.lines()
        .filter(|line| {
            let low = line.to_ascii_lowercase();
            (low.contains("tps6598x") || low.contains("dwc3-apple") || low.contains("apple-dcp"))
                && (low.contains("failed")
                    || low.contains("error")
                    || low.contains("returns -")
                    || low.contains("timeout"))
        })
        .map(|l| l.trim().chars().take(120).collect())
        .take(5)
        .collect()
}

pub fn check_power_supply(root: &Path) -> SafetyCheck {
    let Ok(entries) = fs::read_dir(root) else {
        return SafetyCheck {
            id: "power.ac_and_battery".into(),
            title: "Power".into(),
            severity: CheckSeverity::Warn,
            result: CheckResult::Warn,
            message: "Could not read Linux power supply state.".into(),
            remediation: Some("Ensure the host is plugged into AC power before updating.".into()),
            action: None,
        };
    };

    let mut ac_online: Option<bool> = None;
    let mut battery_pct: Option<u32> = None;
    let mut battery_status: Option<String> = None;

    for entry in entries.flatten() {
        let dir = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let kind = fs::read_to_string(dir.join("type"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();

        if kind == "battery" || (kind.is_empty() && (name.contains("battery") || name.starts_with("bat"))) {
            if let Ok(v) = fs::read_to_string(dir.join("capacity")) {
                if let Ok(pct) = v.trim().parse::<u32>() {
                    battery_pct = Some(pct);
                }
            }
            if let Ok(st) = fs::read_to_string(dir.join("status")) {
                battery_status = Some(st.trim().to_string());
            }
        } else if kind == "mains"
            || (kind.is_empty() && (name.ends_with("-ac") || name == "ac" || name.starts_with("ac")))
        {
            if let Ok(v) = fs::read_to_string(dir.join("online")) {
                let on = v.trim() == "1";
                ac_online = Some(ac_online.unwrap_or(false) || on);
            }
        }
    }

    match (ac_online, battery_pct) {
        // Desktop host (no battery reported)
        (_, None) => SafetyCheck {
            id: "power.ac_and_battery".into(),
            title: "Power".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Pass,
            message: "Mains power (no laptop battery detected).".into(),
            remediation: None,
            action: None,
        },
        // Laptop on battery
        (Some(false), Some(pct)) => SafetyCheck {
            id: "power.ac_and_battery".into(),
            title: "Power".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!(
                "Running on battery ({pct}%, {}). Plug into AC power before updating.",
                battery_status.as_deref().unwrap_or("Discharging")
            ),
            remediation: Some("Connect your MagSafe or USB-C charger, then click Recheck.".into()),
            action: None,
        },
        // Laptop plugged in but battery below 50%
        (Some(true), Some(pct)) if pct < 50 => SafetyCheck {
            id: "power.ac_and_battery".into(),
            title: "Power".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!("Connected to power, but battery is only {pct}% (minimum 50% required)."),
            remediation: Some("Charge to at least 50% (80%+ recommended) before updating.".into()),
            action: None,
        },
        // Laptop plugged in, 50..79%
        (Some(true), Some(pct)) if pct < 80 => SafetyCheck {
            id: "power.ac_and_battery".into(),
            title: "Power".into(),
            severity: CheckSeverity::Warn,
            result: CheckResult::Warn,
            message: format!("Connected to power · {pct}% (80%+ recommended)."),
            remediation: None,
            action: None,
        },
        // Laptop plugged in, >= 80%
        (Some(true), Some(pct)) => SafetyCheck {
            id: "power.ac_and_battery".into(),
            title: "Power".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Pass,
            message: format!("Connected to power · {pct}%."),
            remediation: None,
            action: None,
        },
        // Laptop battery present, AC status unreadable
        (None, Some(pct)) => SafetyCheck {
            id: "power.ac_and_battery".into(),
            title: "Power".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!("Laptop battery is at {pct}%, but AC adapter state could not be confirmed."),
            remediation: Some("Plug into AC power and verify charging status before updating.".into()),
            action: None,
        },
    }
}

async fn check_internal_display() -> (Option<String>, SafetyCheck) {
    let out = timeout(
        Duration::from_secs(2),
        Command::new("hyprctl").args(["monitors", "all", "-j"]).output(),
    )
    .await;
    let Ok(Ok(out)) = out else {
        return (
            None,
            SafetyCheck {
                id: "display.internal".into(),
                title: "Laptop display".into(),
                severity: CheckSeverity::Warn,
                result: CheckResult::Warn,
                message: "Hyprland monitor query unavailable; ensure a non-glasses screen stays visible.".into(),
                remediation: None,
                action: None,
            },
        );
    };
    if !out.status.success() {
        return (
            None,
            SafetyCheck {
                id: "display.internal".into(),
                title: "Laptop display".into(),
                severity: CheckSeverity::Warn,
                result: CheckResult::Warn,
                message: "Could not inspect Hyprland monitors.".into(),
                remediation: None,
                action: None,
            },
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    evaluate_hyprland_monitors_json(&text)
}

pub fn evaluate_hyprland_monitors_json(json_text: &str) -> (Option<String>, SafetyCheck) {
    let Ok(monitors) = serde_json::from_str::<Vec<serde_json::Value>>(json_text) else {
        return (
            None,
            SafetyCheck {
                id: "display.internal".into(),
                title: "Laptop display".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Fail,
                message: "Could not parse Hyprland monitor layout.".into(),
                remediation: None,
                action: None,
            },
        );
    };

    let internal = monitors.iter().find(|m| {
        m.get("name")
            .and_then(|v| v.as_str())
            .is_some_and(|n| n.starts_with("eDP-") || n.starts_with("LVDS-") || n.starts_with("DSI-"))
    });
    let non_glasses_external = monitors.iter().find(|m| {
        let name = m.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let desc = m
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let disabled = m.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false);
        let dpms = m.get("dpmsStatus").and_then(|v| v.as_bool()).unwrap_or(true);
        !name.is_empty()
            && !disabled
            && dpms
            && !["xreal", "nreal", "viture", "rokid", "rayneo"]
                .iter()
                .any(|b| desc.contains(b))
    });

    if let Some(m) = internal {
        let name = m["name"].as_str().unwrap_or("eDP-1").to_string();
        let disabled = m.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false);
        let dpms = m.get("dpmsStatus").and_then(|v| v.as_bool()).unwrap_or(true);
        if disabled || !dpms {
            return (
                Some(name.clone()),
                SafetyCheck {
                    id: "display.internal".into(),
                    title: "Laptop display".into(),
                    severity: CheckSeverity::Block,
                    result: CheckResult::Fail,
                    message: format!(
                        "Laptop display ({name}) is off. The updater must run on a display that won't disconnect when the glasses reboot."
                    ),
                    remediation: Some("Turn on the laptop display (`holos-display laptop on`), then click Recheck.".into()),
                    action: Some("laptop_on".into()),
                },
            );
        }
        return (
            Some(name.clone()),
            SafetyCheck {
                id: "display.internal".into(),
                title: "Laptop display".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Pass,
                message: format!("Laptop display ({name}) is active and awake."),
                remediation: None,
                action: None,
            },
        );
    }

    if let Some(m) = non_glasses_external {
        let name = m["name"].as_str().unwrap_or("monitor").to_string();
        return (
            Some(name.clone()),
            SafetyCheck {
                id: "display.internal".into(),
                title: "Host display".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Pass,
                message: format!("Independent host display ({name}) is active."),
                remediation: None,
                action: None,
            },
        );
    }

    (
        None,
        SafetyCheck {
            id: "display.internal".into(),
            title: "Host display".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: "No independent display found outside the AR glasses.".into(),
            remediation: Some("Enable your laptop screen or attach an external monitor first.".into()),
            action: Some("laptop_on".into()),
        },
    )
}

async fn check_session_and_lid() -> SafetyCheck {
    // Session lock check via Omarchy helper if present.
    if let Ok(Ok(status)) = timeout(
        Duration::from_secs(1),
        Command::new("omarchy-hyprland-session-locked")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await
    {
        if status.success() {
            return SafetyCheck {
                id: "session.unlocked_and_lid".into(),
                title: "Session & lid".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Fail,
                message: "Desktop session is locked.".into(),
                remediation: Some("Unlock the session and keep the lid open during the update.".into()),
                action: None,
            };
        }
    }

    // Check ACPI lid state if exposed by the kernel.
    if let Ok(entries) = fs::read_dir("/proc/acpi/button/lid") {
        for entry in entries.flatten() {
            if let Ok(text) = fs::read_to_string(entry.path().join("state")) {
                if text.to_ascii_lowercase().contains("closed") {
                    return SafetyCheck {
                        id: "session.unlocked_and_lid".into(),
                        title: "Session & lid".into(),
                        severity: CheckSeverity::Block,
                        result: CheckResult::Fail,
                        message: "Laptop lid is closed (logind may suspend on lid events despite sleep inhibitors).".into(),
                        remediation: Some("Open the laptop lid and keep it open until verification completes.".into()),
                        action: None,
                    };
                }
            }
        }
    }

    SafetyCheck {
        id: "session.unlocked_and_lid".into(),
        title: "Session & lid".into(),
        severity: CheckSeverity::Block,
        result: CheckResult::Pass,
        message: "Session unlocked; keep the laptop lid open throughout the update.".into(),
        remediation: None,
        action: None,
    }
}

pub fn check_webhid_browser() -> (Option<String>, SafetyCheck) {
    let candidates = [
        ("google-chrome-stable", "Google Chrome"),
        ("google-chrome", "Google Chrome"),
        ("chromium", "Chromium"),
        ("brave", "Brave"),
        ("vivaldi", "Vivaldi"),
    ];
    for (bin, label) in candidates {
        if let Some(path) = find_in_path(bin) {
            let resolved = fs::canonicalize(&path).unwrap_or(path);
            let s = resolved.to_string_lossy();
            if s.contains("/snap/") || s.contains("flatpak") {
                return (
                    None,
                    SafetyCheck {
                        id: "browser.webhid".into(),
                        title: "WebHID browser".into(),
                        severity: CheckSeverity::Block,
                        result: CheckResult::Fail,
                        message: format!(
                            "{label} appears to be sandboxed ({s}), which breaks Linux WebHID access."
                        ),
                        remediation: Some(
                            "Install a native distro package of Google Chrome or Chromium.".into(),
                        ),
                        action: None,
                    },
                );
            }
            return (
                Some(bin.into()),
                SafetyCheck {
                    id: "browser.webhid".into(),
                    title: "WebHID browser".into(),
                    severity: CheckSeverity::Block,
                    result: CheckResult::Pass,
                    message: format!("Native {label} available ({}).", resolved.display()),
                    remediation: None,
                    action: None,
                },
            );
        }
    }
    (
        None,
        SafetyCheck {
            id: "browser.webhid".into(),
            title: "WebHID browser".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: "No native Chromium-based browser with WebHID support found.".into(),
            remediation: Some("Install Google Chrome or Chromium natively (not Snap/Flatpak).".into()),
            action: None,
        },
    )
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join(bin);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Inspect `/sys/bus/hid/devices` for XREAL's vendor-defined (`Usage Page 0xFF00`) HID interface
/// and verify that the current unprivileged user has `R_OK | W_OK` on `/dev/hidrawN`.
pub fn check_runtime_hid_access(
    spec: &XrealFirmwareSpec,
    bootloader_detected: bool,
    sys_hid: &Path,
) -> SafetyCheck {
    let target_pid = if bootloader_detected {
        spec.bootloader_pid.to_ascii_uppercase()
    } else {
        spec.runtime_pid.to_ascii_uppercase()
    };
    let target_vid = spec.vendor_id.to_ascii_uppercase();
    let needle = format!("{target_vid}:{target_pid}");

    let Ok(entries) = fs::read_dir(sys_hid) else {
        return SafetyCheck {
            id: "usb.runtime_hid".into(),
            title: "USB HID permissions".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: "Cannot inspect /sys/bus/hid/devices.".into(),
            remediation: Some(udev_install_remediation(spec)),
            action: None,
        };
    };

    let mut matched_nodes: Vec<(PathBuf, bool)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_uppercase();
        if !name.contains(&needle) {
            continue;
        }
        let dev_dir = entry.path();
        // Check whether report_descriptor begins with Vendor Defined Usage Page 0xFF00 (`06 00 ff`).
        let is_vendor_ota_iface = fs::read(dev_dir.join("report_descriptor"))
            .ok()
            .is_some_and(|raw| raw.len() >= 3 && raw[0] == 0x06 && raw[1] == 0x00 && raw[2] == 0xff);
        if let Ok(hidraws) = fs::read_dir(dev_dir.join("hidraw")) {
            for h in hidraws.flatten() {
                let node = PathBuf::from("/dev").join(h.file_name());
                matched_nodes.push((node, is_vendor_ota_iface));
            }
        }
    }

    if matched_nodes.is_empty() {
        return SafetyCheck {
            id: "usb.runtime_hid".into(),
            title: "USB HID permissions".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!("No /dev/hidraw node found for {}:{}.", spec.vendor_id, target_pid.to_ascii_lowercase()),
            remediation: Some("Reconnect the glasses directly to a USB-C data port.".into()),
            action: None,
        };
    }

    // Prefer the vendor 0xFF00 interface node if identified; otherwise require all matched nodes readable/writable.
    let target_nodes: Vec<&PathBuf> = if matched_nodes.iter().any(|(_, v)| *v) {
        matched_nodes
            .iter()
            .filter(|(_, v)| *v)
            .map(|(p, _)| p)
            .collect()
    } else {
        matched_nodes.iter().map(|(p, _)| p).collect()
    };

    let mut denied = Vec::new();
    for node in &target_nodes {
        if !can_rw_device(node) {
            denied.push(node.display().to_string());
        }
    }

    if denied.is_empty() {
        let names: Vec<String> = target_nodes.iter().map(|p| p.display().to_string()).collect();
        SafetyCheck {
            id: "usb.runtime_hid".into(),
            title: "USB HID permissions".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Pass,
            message: format!("Read/write WebHID access confirmed on {}.", names.join(", ")),
            remediation: None,
            action: None,
        }
    } else {
        SafetyCheck {
            id: "usb.runtime_hid".into(),
            title: "USB HID permissions".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!(
                "No read/write permission on {} (currently root-only).",
                denied.join(", ")
            ),
            remediation: Some(udev_install_remediation(spec)),
            action: None,
        }
    }
}

fn can_rw_device(path: &Path) -> bool {
    let Ok(cpath) = CString::new(path.to_string_lossy().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
}

/// Verify that an installed udev rule sorting `< 73` (before `73-seat-late.rules`) grants
/// non-root `hidraw` access to the XREAL 1S bootloader PID (`3318:043d`) so recovery isn't locked out.
pub fn check_bootloader_udev_rule(spec: &XrealFirmwareSpec, rule_dirs: &[&Path]) -> SafetyCheck {
    if let Some(file) = find_effective_hidraw_rule(&spec.vendor_id, &spec.bootloader_pid, rule_dirs) {
        SafetyCheck {
            id: "usb.bootloader_rule".into(),
            title: "Bootloader udev rule".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Pass,
            message: format!(
                "Bootloader PID {}:{} covered by {} (before 73-seat-late.rules).",
                spec.vendor_id,
                spec.bootloader_pid,
                file.display()
            ),
            remediation: None,
            action: None,
        }
    } else {
        SafetyCheck {
            id: "usb.bootloader_rule".into(),
            title: "Bootloader udev rule".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!(
                "No effective udev rule (< 73) covers bootloader HID {}:{} for recovery.",
                spec.vendor_id, spec.bootloader_pid
            ),
            remediation: Some(udev_install_remediation(spec)),
            action: None,
        }
    }
}

pub fn find_effective_hidraw_rule(vid: &str, pid: &str, rule_dirs: &[&Path]) -> Option<PathBuf> {
    let vid_l = vid.to_ascii_lowercase();
    let pid_l = pid.to_ascii_lowercase();
    for dir in rule_dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        files.sort();
        for file in files {
            let fname = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !fname.ends_with(".rules") {
                continue;
            }
            let prefix_num: Option<u32> = fname
                .split('-')
                .next()
                .and_then(|s| s.parse::<u32>().ok());
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            for line in text.lines() {
                let l = line.trim();
                if l.is_empty() || l.starts_with('#') {
                    continue;
                }
                let low = l.to_ascii_lowercase();
                let matches_hidraw =
                    low.contains("subsystem==\"hidraw\"") || low.contains("kernel==\"hidraw*\"");
                let matches_vid = low.contains(&format!("attrs{{idvendor}}==\"{vid_l}\""))
                    || low.contains(&format!("attr{{idvendor}}==\"{vid_l}\""));
                if !matches_hidraw || !matches_vid {
                    continue;
                }
                // Either vendor-wide (no idProduct filter) OR explicitly matches bootloader PID / glob.
                let has_pid_filter = low.contains("idproduct");
                let matches_pid = !has_pid_filter
                    || low.contains(&format!("\"{pid_l}\""))
                    || (pid_l == "043d" && low.contains("\"043[de]\""));
                if !matches_pid {
                    continue;
                }
                let grants_uaccess =
                    low.contains("tag+=\"uaccess\"") && prefix_num.is_some_and(|n| n < 73);
                let grants_world = low.contains("mode=\"0666\"");
                if grants_uaccess || grants_world {
                    return Some(file);
                }
            }
        }
    }
    None
}

fn udev_install_remediation(spec: &XrealFirmwareSpec) -> String {
    format!(
        "Install udev rule once (covers runtime {}:{} & bootloader {}:{}):\n  sudo cp /home/ruttydm/Work/holos/udev/70-holos-glasses.rules /etc/udev/rules.d/ && sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=hidraw",
        spec.vendor_id, spec.runtime_pid, spec.vendor_id, spec.bootloader_pid
    )
}

fn check_glasses_mode_and_audio(status: &FirmwareStatusReport) -> SafetyCheck {
    if status.mode_3d == Some(true) {
        return SafetyCheck {
            id: "glasses.mode_and_audio".into(),
            title: "Glasses display & audio mode".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: "Glasses are currently in 3D SBS mode. Switch back to standard 2D before updating.".into(),
            remediation: Some("Switch Input to 2D on the Glasses page, wait 3 seconds, then click Recheck.".into()),
            action: Some("set_2d".into()),
        };
    }
    if status.mode_3d.is_none() && status.maintenance.is_none() {
        return SafetyCheck {
            id: "glasses.mode_and_audio".into(),
            title: "Glasses display & audio mode".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: "Could not read current 2D/3D and audio mode from the glasses (port 52999).".into(),
            remediation: Some("Verify TCP/IP is enabled in the glasses OSD Developer menu and reconnect.".into()),
            action: None,
        };
    }
    let mut warnings = Vec::new();
    if status.ultrawide == Some(true) {
        warnings.push("UltraWide is currently ON (standard 16:10 2D is recommended before updating)");
    }
    if let Some(ref proto) = status.audio_protocol {
        if !proto.eq_ignore_ascii_case("UAC") {
            warnings.push("Audio protocol is not UAC (XREAL recommends Default DP Audio OFF before OTA)");
        }
    }
    if warnings.is_empty() {
        SafetyCheck {
            id: "glasses.mode_and_audio".into(),
            title: "Glasses display & audio mode".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Pass,
            message: format!(
                "2D input · {} audio.",
                status.audio_protocol.as_deref().unwrap_or("recorded")
            ),
            remediation: None,
            action: None,
        }
    } else {
        SafetyCheck {
            id: "glasses.mode_and_audio".into(),
            title: "Glasses display & audio mode".into(),
            severity: CheckSeverity::Warn,
            result: CheckResult::Warn,
            message: warnings.join("; "),
            remediation: Some("Switch to standard 2D and keep UAC audio active.".into()),
            action: None,
        }
    }
}

fn check_conflicting_apps() -> SafetyCheck {
    let mut running = Vec::new();
    // Check live holofact-view state file
    let hf_state = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("holofact-view.state.json");
    if let Ok(text) = fs::read_to_string(&hf_state) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(pid) = v.get("pid").and_then(|p| p.as_u64()) {
                if maintenance::is_pid_alive(pid as u32) {
                    running.push("holofact-view".to_string());
                }
            }
        }
    }
    // Check /proc cmdlines for stereo test scripts
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if let Ok(cmd) = fs::read(entry.path().join("cmdline")) {
                let s = String::from_utf8_lossy(&cmd);
                if s.contains("holos-stereo-test") || s.contains("xreal-stereo-test") {
                    running.push("holos-stereo-test".to_string());
                }
            }
        }
    }
    running.sort();
    running.dedup();

    if running.is_empty() {
        SafetyCheck {
            id: "conflicts.apps".into(),
            title: "Conflicting apps".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Pass,
            message: "No Holofact or stereo-test viewers running.".into(),
            remediation: None,
            action: None,
        }
    } else {
        SafetyCheck {
            id: "conflicts.apps".into(),
            title: "Conflicting apps".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!("Close conflicting app(s) first: {}.", running.join(", ")),
            remediation: Some("Close any open Holofact or stereo test window, then click Recheck.".into()),
            action: None,
        }
    }
}

async fn check_daemon_maintenance(sock_path: &Path) -> SafetyCheck {
    match maintenance::probe_daemon_maintenance_support(sock_path).await {
        Ok(_) => SafetyCheck {
            id: "daemon.maintenance".into(),
            title: "Holos daemon maintenance".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Pass,
            message: "holosd is running and supports safe firmware maintenance mode.".into(),
            remediation: None,
            action: None,
        },
        Err(why) => SafetyCheck {
            id: "daemon.maintenance".into(),
            title: "Holos daemon maintenance".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: why,
            remediation: Some("Run `systemctl --user restart holosd.service`, then click Recheck.".into()),
            action: None,
        },
    }
}

fn check_systemd_inhibit() -> SafetyCheck {
    if find_in_path("systemd-inhibit").is_some() {
        SafetyCheck {
            id: "inhibit.available".into(),
            title: "Sleep protection".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Pass,
            message: "systemd-inhibit available to block sleep, shutdown and idle lock.".into(),
            remediation: None,
            action: None,
        }
    } else {
        SafetyCheck {
            id: "inhibit.available".into(),
            title: "Sleep protection".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: "systemd-inhibit was not found on PATH.".into(),
            remediation: Some("Install systemd utilities so Holos can block sleep during firmware updates.".into()),
            action: None,
        }
    }
}

/// Validate that a URL belongs strictly to an allowlisted official vendor OTA/support origin.
pub fn is_allowed_vendor_url(url: &str) -> bool {
    ALLOWED_UPDATER_PREFIXES
        .iter()
        .any(|prefix| url.starts_with(prefix))
}

/// Launch an isolated native Chromium/Chrome window on the verified internal display (`eDP-*`)
/// pointed strictly at an allowlisted official vendor URL.
pub async fn open_vendor_updater(
    session: &mut maintenance::MaintenanceSession,
    url: &str,
) -> Result<OpenUpdaterReport, String> {
    if !is_allowed_vendor_url(url) {
        return Err(format!("Refusing to open non-allowlisted updater URL: {url}"));
    }
    let (browser_opt, bcheck) = check_webhid_browser();
    let browser = browser_opt.ok_or(bcheck.message)?;
    let (internal_mon, dcheck) = check_internal_display().await;
    if dcheck.is_blocking_failure() {
        return Err(dcheck.message);
    }

    // Focus the internal monitor first so Hyprland places the new browser window on it.
    if let Some(ref mon) = internal_mon {
        let _ = Command::new("hyprctl")
            .args(["dispatch", "focusmonitor", mon])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    // Dedicated ephemeral Chrome profile guarantees a fresh browser window (never hijacked
    // by an existing Chrome window that might live on DP-1).
    let profile_dir = maintenance::runtime_dir().join(format!("ota-browser-{}", session.session_id));
    let _ = fs::create_dir_all(&profile_dir);

    let child = std::process::Command::new(&browser)
        .args([
            "--incognito",
            "--new-window",
            "--no-first-run",
            "--no-default-browser-check",
        ])
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to launch {browser}: {e}"))?;

    let browser_pid = child.id();
    let monitor_verified = verify_browser_on_monitor(browser_pid, internal_mon.as_deref()).await;

    session.phase = maintenance::MaintenancePhase::VendorUpdaterOpen;
    session.updater_url = url.to_string();
    session.updated_at_ms = crate::ipc::now_unix_ms();
    maintenance::save_session(session)?;

    let message = if monitor_verified {
        format!(
            "Opened official updater in {browser} on {}. Continue in the browser, then click Verify when the vendor reports completion.",
            internal_mon.as_deref().unwrap_or("host display")
        )
    } else {
        format!(
            "Opened official updater in {browser}. Confirm the browser window is on your laptop screen ({}) before starting the flash.",
            internal_mon.as_deref().unwrap_or("eDP-1")
        )
    };

    Ok(OpenUpdaterReport {
        schema: FIRMWARE_SCHEMA_VERSION,
        session_id: session.session_id.clone(),
        url: url.to_string(),
        browser,
        target_monitor: internal_mon,
        monitor_verified,
        message,
    })
}

async fn verify_browser_on_monitor(browser_pid: u32, target_mon: Option<&str>) -> bool {
    let Some(mon) = target_mon else {
        return false;
    };
    let target_id = hyprland_monitor_id(mon).await;
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Ok(Ok(out)) = timeout(
            Duration::from_secs(1),
            Command::new("hyprctl").args(["clients", "-j"]).output(),
        )
        .await
        {
            if let Ok(clients) = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout) {
                if let Some(win) = clients.iter().find(|c| {
                    c.get("pid").and_then(|p| p.as_u64()) == Some(browser_pid as u64)
                }) {
                    let win_mon = win.get("monitor").and_then(|m| m.as_i64());
                    if target_id.is_some() && win_mon == target_id {
                        return true;
                    }
                    // Attempt to move the window onto the internal display if it spawned elsewhere.
                    if let Some(addr) = win.get("address").and_then(|a| a.as_str()) {
                        let _ = Command::new("hyprctl")
                            .args([
                                "dispatch",
                                "movewindow",
                                &format!("mon:{mon}"),
                            ])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .await;
                        let _ = Command::new("hyprctl")
                            .args(["dispatch", "focuswindow", &format!("address:{addr}")])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .await;
                    }
                }
            }
        }
    }
    false
}

async fn hyprland_monitor_id(name: &str) -> Option<i64> {
    let out = timeout(
        Duration::from_secs(1),
        Command::new("hyprctl").args(["monitors", "-j"]).output(),
    )
    .await
    .ok()?
    .ok()?;
    let mons: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).ok()?;
    mons.iter()
        .find(|m| m.get("name").and_then(|n| n.as_str()) == Some(name))
        .and_then(|m| m.get("id").and_then(|id| id.as_i64()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmware::xreal_1s_spec;

    #[test]
    fn udev_rule_parser_requires_ordering_before_73_for_uaccess() {
        let dir = std::env::temp_dir().join(format!("holos-udev-test-{}", crate::ipc::now_unix_ms()));
        fs::create_dir_all(&dir).unwrap();

        // 99-xreal.rules with TAG+="uaccess" only MUST fail (runs after 73-seat-late.rules!)
        fs::write(
            dir.join("99-xreal.rules"),
            "SUBSYSTEM==\"hidraw\", ATTRS{idVendor}==\"3318\", MODE=\"0660\", TAG+=\"uaccess\"\n",
        )
        .unwrap();
        assert!(find_effective_hidraw_rule("3318", "043d", &[dir.as_path()]).is_none());

        // Rule restricted only to 043e MUST NOT satisfy bootloader 043d check!
        fs::write(
            dir.join("65-xreal-runtime-only.rules"),
            "SUBSYSTEM==\"hidraw\", ATTRS{idVendor}==\"3318\", ATTRS{idProduct}==\"043e\", MODE=\"0660\", TAG+=\"uaccess\"\n",
        )
        .unwrap();
        assert!(find_effective_hidraw_rule("3318", "043d", &[dir.as_path()]).is_none());

        // 70-holos-glasses.rules vendor-wide before 73 MUST pass for 043d!
        fs::write(
            dir.join("70-holos-glasses.rules"),
            "SUBSYSTEM==\"hidraw\", ATTRS{idVendor}==\"3318\", MODE=\"0660\", TAG+=\"uaccess\"\n",
        )
        .unwrap();
        let matched = find_effective_hidraw_rule("3318", "043d", &[dir.as_path()]).unwrap();
        assert!(matched.ends_with("70-holos-glasses.rules"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn power_supply_blocks_battery_and_low_charge() {
        let dir = std::env::temp_dir().join(format!("holos-pwr-test-{}", crate::ipc::now_unix_ms()));
        let ac = dir.join("macsmc-ac");
        let bat = dir.join("macsmc-battery");
        fs::create_dir_all(&ac).unwrap();
        fs::create_dir_all(&bat).unwrap();
        fs::write(ac.join("type"), "Mains\n").unwrap();
        fs::write(bat.join("type"), "Battery\n").unwrap();

        fs::write(ac.join("online"), "0\n").unwrap();
        fs::write(bat.join("capacity"), "75\n").unwrap();
        fs::write(bat.join("status"), "Discharging\n").unwrap();
        let on_bat = check_power_supply(&dir);
        assert!(on_bat.is_blocking_failure());

        fs::write(ac.join("online"), "1\n").unwrap();
        fs::write(bat.join("capacity"), "40\n").unwrap();
        let low_ac = check_power_supply(&dir);
        assert!(low_ac.is_blocking_failure());

        fs::write(bat.join("capacity"), "65\n").unwrap();
        let mid_ac = check_power_supply(&dir);
        assert_eq!(mid_ac.result, CheckResult::Warn);
        assert!(!mid_ac.is_blocking_failure());

        fs::write(bat.join("capacity"), "92\n").unwrap();
        let good_ac = check_power_supply(&dir);
        assert_eq!(good_ac.result, CheckResult::Pass);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hyprland_monitor_check_blocks_disabled_edp() {
        let off = r#"[{"name":"eDP-1","disabled":true,"dpmsStatus":true},{"name":"DP-1","description":"Nreal XREAL 1S","disabled":false,"dpmsStatus":true}]"#;
        let (mon, check) = evaluate_hyprland_monitors_json(off);
        assert_eq!(mon.as_deref(), Some("eDP-1"));
        assert!(check.is_blocking_failure());
        assert_eq!(check.action.as_deref(), Some("laptop_on"));

        let on = r#"[{"name":"eDP-1","disabled":false,"dpmsStatus":true},{"name":"DP-1","description":"Nreal XREAL 1S","disabled":false,"dpmsStatus":true}]"#;
        let (_, ok) = evaluate_hyprland_monitors_json(on);
        assert_eq!(ok.result, CheckResult::Pass);
    }

    #[test]
    fn parses_asahi_typec_journal_warnings_and_allowlists_vendor_urls() {
        let log = "kernel: tps6598x: failed to place Type-C mux in safe mode: -110\nkernel: benign line\nkernel: dwc3-apple: PM: device_prepare(): genpd_prepare returns -11\n";
        let errs = parse_typec_journal_errors(log);
        assert_eq!(errs.len(), 2);

        let spec = xreal_1s_spec();
        assert!(is_allowed_vendor_url(&spec.updater_url));
        assert!(is_allowed_vendor_url(&spec.recovery_url));
        assert!(!is_allowed_vendor_url("https://evil.example.com/ota"));
        assert!(!is_allowed_vendor_url("http://www.xreal.com/ota"));
    }
}
