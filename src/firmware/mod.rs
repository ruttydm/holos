//! Guided official-OTA firmware manager for Holos multi-brand AR glasses.
//!
//! Safety architecture:
//! - Holos NEVER writes firmware bytes, enters bootloaders, wipes userdata, or
//!   implements proprietary flashing protocols.
//! - Holos owns read-only release discovery, host/device preflight safety checks,
//!   cross-process maintenance mode (quiescing TCP/HID/display automation + holding
//!   sleep/shutdown/idle inhibition), verified official-browser handoff, and
//!   read-only post-upgrade verification.

pub mod maintenance;
pub mod preflight;
pub mod verify;
pub mod xreal;

use crate::control::GlassesState;
use crate::drivers::{self, GlassesBrand, xreal_x1};
use crate::ipc::MaintenanceStatus;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

pub const FIRMWARE_SCHEMA_VERSION: u32 = 1;

/// Official XREAL 1S guided WebHID portal specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XrealFirmwareSpec {
    pub model: String,
    pub hardware_code: u32,
    pub expected_hw_version: String,
    pub vendor_id: String,
    pub runtime_pid: String,
    pub bootloader_pid: String,
    pub updater_url: String,
    pub recovery_url: String,
    pub support_url: String,
}

/// Explicit per-device firmware update capability. Defaults strictly to `Unsupported`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
        spec: XrealFirmwareSpec,
    },
}

impl FirmwareSupport {
    pub fn provider_id(&self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::VendorInstructions { .. } => "vendor_instructions",
            Self::GuidedWebHid { .. } => "xreal_webhid",
        }
    }

    pub fn is_guided(&self) -> bool {
        matches!(self, Self::GuidedWebHid { .. })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VersionTuple {
    pub sw_version: Option<String>,
    pub system_version: Option<String>,
    pub dsp_version: Option<String>,
}

impl VersionTuple {
    pub fn from_glasses(g: &GlassesState) -> Self {
        Self {
            sw_version: g.sw_version.clone(),
            system_version: g.system_version.clone(),
            dsp_version: g.dsp_version.clone(),
        }
    }

    /// Short human-friendly pilot/software version (e.g. `"1.9.1"` from `"1.9.1.20260914175625"`).
    pub fn short_sw(&self) -> Option<String> {
        self.sw_version.as_deref().map(short_version_label)
    }

    pub fn is_complete(&self) -> bool {
        self.sw_version.as_deref().is_some_and(|s| !s.is_empty())
            && self
                .system_version
                .as_deref()
                .is_some_and(|s| !s.is_empty())
            && self.dsp_version.as_deref().is_some_and(|s| !s.is_empty())
    }
}

pub fn short_version_label(full: &str) -> String {
    let parts: Vec<&str> = full.trim().split('.').collect();
    if parts.len() >= 3 && parts[0..3].iter().all(|p| p.chars().all(|c| c.is_ascii_digit())) {
        format!("{}.{}.{}", parts[0], parts[1], parts[2])
    } else {
        full.trim().to_string()
    }
}

/// Redact a serial number before storing in logs/journals/diagnostics (`****0262`).
pub fn redact_serial(serial: Option<&str>) -> Option<String> {
    let s = serial?.trim();
    if s.is_empty() {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 4 {
        return Some("****".into());
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    Some(format!("****{tail}"))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PhysicalUsbDevice {
    pub usb_path: String,
    pub vendor_id: String,
    pub product_id: String,
    pub product: String,
    pub bootloader_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckSeverity {
    Block,
    Warn,
    Info,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckResult {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyCheck {
    pub id: String,
    pub title: String,
    pub severity: CheckSeverity,
    pub result: CheckResult,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

impl SafetyCheck {
    pub fn is_blocking_failure(&self) -> bool {
        self.severity == CheckSeverity::Block && self.result == CheckResult::Fail
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentStatus {
    UpToDate,
    UpdateAvailable,
    InstalledNewer,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentDiff {
    pub component: String,
    pub label: String,
    pub installed: Option<String>,
    pub target: Option<String>,
    pub status: ComponentStatus,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangelogEntry {
    pub title: String,
    pub features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryInfo {
    pub url: String,
    pub version_label: String,
    pub versions: VersionTuple,
    pub change_date: Option<String>,
    pub wipes_user_data: bool,
    pub restores_installed_version: bool,
    pub notice: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareStatusReport {
    pub schema: u32,
    pub connected: bool,
    pub bootloader_detected: bool,
    pub device_count: usize,
    pub product_name: Option<String>,
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub usb_path: Option<String>,
    pub hw_version: Option<String>,
    pub serial_redacted: Option<String>,
    pub installed: VersionTuple,
    pub audio_protocol: Option<String>,
    pub mode_3d: Option<bool>,
    pub ultrawide: Option<bool>,
    pub support: FirmwareSupport,
    pub maintenance: Option<MaintenanceStatus>,
    pub session: Option<maintenance::MaintenanceSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareCheckReport {
    pub schema: u32,
    pub provider: String,
    pub eligible: bool,
    pub update_available: bool,
    pub installed: VersionTuple,
    pub target: VersionTuple,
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

/// Resolve firmware support strictly from validated physical USB VID:PID and hardware revision.
/// Unknown, ambiguous, or unvalidated revisions ALWAYS return `Unsupported` or `VendorInstructions`.
pub fn resolve_firmware_support(
    vid: u16,
    pid: u16,
    hw_version: Option<&str>,
) -> FirmwareSupport {
    match (vid, pid) {
        // XREAL 1S runtime (043e) or U-Boot bootloader (043d), validated on GF_6 hardware revision.
        (xreal_x1::VID_XREAL, xreal_x1::PID_1S) => {
            if hw_version.is_some_and(|hw| hw.trim().eq_ignore_ascii_case("GF_6")) {
                FirmwareSupport::GuidedWebHid {
                    provider: "xreal_webhid".into(),
                    spec: xreal_1s_spec(),
                }
            } else {
                FirmwareSupport::VendorInstructions {
                    provider: "xreal".into(),
                    label: "XREAL Web OTA".into(),
                    url: "https://www.xreal.com/ota".into(),
                    summary: "Hardware revision could not be verified as GF_6. Use XREAL's official updater directly on a supported host.".into(),
                }
            }
        }
        (xreal_x1::VID_XREAL, xreal_x1::PID_1S_UBOOT) => FirmwareSupport::GuidedWebHid {
            provider: "xreal_webhid".into(),
            spec: xreal_1s_spec(),
        },
        // XREAL One / One Pro / 1 Pro+ (validated vendor portal; guided flow pending per-model hardware verification).
        (
            xreal_x1::VID_XREAL,
            xreal_x1::PID_ONE
            | xreal_x1::PID_ONE_UBOOT
            | xreal_x1::PID_ONE_PRO
            | xreal_x1::PID_ONE_PRO_UBOOT
            | xreal_x1::PID_ONE_PRO_PLUS
            | xreal_x1::PID_ONE_PRO_PLUS_UBOOT,
        ) => FirmwareSupport::VendorInstructions {
            provider: "xreal".into(),
            label: "XREAL Web OTA".into(),
            url: "https://www.xreal.com/ota".into(),
            summary: "Update via XREAL's official WebHID portal in Chrome (Windows/macOS recommended) or via Beam Pro.".into(),
        },
        // XREAL Air / Air 2 / Air 2 Pro / Air 2 Ultra.
        (xreal_x1::VID_XREAL, 0x0423 | 0x0424 | 0x0425 | 0x0426 | 0x0427 | 0x0428 | 0x0431 | 0x0432) => {
            FirmwareSupport::VendorInstructions {
                provider: "xreal_air".into(),
                label: "XREAL Support Updater".into(),
                url: "https://www.xreal.com/support/update".into(),
                summary: "XREAL Air series uses model-specific official updaters (SOC + DP order matters). Follow XREAL's official support page.".into(),
            }
        }
        // VITURE family.
        (0x35ca, _) => FirmwareSupport::VendorInstructions {
            provider: "viture".into(),
            label: "VITURE Firmware Updater".into(),
            url: "https://www.viture.com/en-US/firmware/update".into(),
            summary: "Use VITURE's official Chrome WebHID updater. Recalibrate the glasses after updating as instructed by VITURE.".into(),
        },
        // RayNeo / TCL family (shared USB IDs prevent automatic per-SKU resolution).
        (0x1bbb, 0xaf50) | (0x3941, _) => FirmwareSupport::VendorInstructions {
            provider: "rayneo".into(),
            label: "RayNeo Official OTA".into(),
            url: "https://ota.rayneo.com/".into(),
            summary: "RayNeo models share USB IDs across SKUs. Select your exact model inside RayNeo's official OTA portal or RayNeo XR app.".into(),
        },
        // Rokid tethered Air / Max / Max 2 (no verified official desktop web updater).
        (0x04d2, 0x162d | 0x162f | 0x2002) => FirmwareSupport::VendorInstructions {
            provider: "rokid".into(),
            label: "Rokid Support".into(),
            url: "https://global.rokid.com/pages/faq".into(),
            summary: "Rokid Air/Max updates are delivered through official Rokid Android/Station companion software rather than a desktop web updater.".into(),
        },
        _ => FirmwareSupport::Unsupported,
    }
}

pub fn xreal_1s_spec() -> XrealFirmwareSpec {
    XrealFirmwareSpec {
        model: "XREAL 1S".into(),
        hardware_code: 9,
        expected_hw_version: "GF_6".into(),
        vendor_id: "3318".into(),
        runtime_pid: "043e".into(),
        bootloader_pid: "043d".into(),
        updater_url: "https://www.xreal.com/ota?otaDebug=1".into(),
        recovery_url: "https://www.xreal.com/ota/recovery?otaDebug=1".into(),
        support_url: "https://www.xreal.com/support".into(),
    }
}

/// Scan `/sys/bus/usb/devices` for all physically connected supported glasses (including XREAL bootloaders).
pub fn scan_physical_glasses_usb() -> Vec<PhysicalUsbDevice> {
    scan_physical_glasses_in(Path::new("/sys/bus/usb/devices"))
}

pub fn scan_physical_glasses_in(sys_usb: &Path) -> Vec<PhysicalUsbDevice> {
    let Ok(entries) = fs::read_dir(sys_usb) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(vid_s) = read_trimmed(&dir.join("idVendor")) else {
            continue;
        };
        let Some(pid_s) = read_trimmed(&dir.join("idProduct")) else {
            continue;
        };
        let Ok(vid) = u16::from_str_radix(&vid_s, 16) else {
            continue;
        };
        let Ok(pid) = u16::from_str_radix(&pid_s, 16) else {
            continue;
        };
        if !is_known_glasses_usb(vid, pid) {
            continue;
        }
        let product = read_trimmed(&dir.join("product")).unwrap_or_else(|| {
            if vid == xreal_x1::VID_XREAL && pid == xreal_x1::PID_1S_UBOOT {
                "XREAL 1S (Bootloader)".into()
            } else {
                drivers::lookup_model_by_ids(vid, pid)
                    .map(|m| m.model.to_string())
                    .unwrap_or_else(|| format!("AR Glasses ({vid:04x}:{pid:04x})"))
            }
        });
        let bootloader_mode = is_known_bootloader_pid(vid, pid);
        found.push(PhysicalUsbDevice {
            usb_path: entry.file_name().to_string_lossy().into_owned(),
            vendor_id: format!("{vid:04x}"),
            product_id: format!("{pid:04x}"),
            product,
            bootloader_mode,
        });
    }
    found.sort_by(|a, b| a.usb_path.cmp(&b.usb_path));
    found
}

pub fn is_known_bootloader_pid(vid: u16, pid: u16) -> bool {
    vid == xreal_x1::VID_XREAL
        && matches!(
            pid,
            xreal_x1::PID_1S_UBOOT
                | xreal_x1::PID_ONE_UBOOT
                | xreal_x1::PID_ONE_PRO_UBOOT
                | xreal_x1::PID_ONE_PRO_PLUS_UBOOT
                | 0x0423
                | 0x0425
                | 0x0427
                | 0x0431
        )
}

fn is_known_glasses_usb(vid: u16, pid: u16) -> bool {
    if is_known_bootloader_pid(vid, pid) {
        return true;
    }
    if drivers::lookup_model_by_ids(vid, pid).is_some() {
        return true;
    }
    // Any VITURE / RayNeo GT / XREAL glasses PID (excluding XREAL Neo 043b/043c hub accessory).
    match vid {
        0x35ca | 0x3941 => true,
        0x1bbb => pid == 0xaf50,
        0x04d2 => matches!(pid, 0x162d | 0x162f | 0x2002),
        _ => false,
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Build the live read-only firmware status snapshot.
/// Never opens TCP/HID hardware ports while firmware maintenance mode is active!
pub async fn collect_status() -> FirmwareStatusReport {
    let session = maintenance::load_session();
    let maint = maintenance::active_maintenance_status();
    let usb_devs = scan_physical_glasses_usb();
    let device_count = usb_devs.len();
    let primary = (device_count == 1).then(|| usb_devs[0].clone());
    let bootloader_detected = usb_devs.iter().any(|d| d.bootloader_mode);

    // During active maintenance we MUST NOT probe hardware over TCP/HID; report from the
    // saved session snapshot + passive sysfs USB state only.
    if maint.as_ref().is_some_and(|m| m.hardware_access_blocked) {
        let sess = session.clone();
        let support = primary
            .as_ref()
            .and_then(|d| {
                let vid = u16::from_str_radix(&d.vendor_id, 16).ok()?;
                let pid = u16::from_str_radix(&d.product_id, 16).ok()?;
                let hw = sess.as_ref().and_then(|s| s.hw_version.as_deref());
                Some(resolve_firmware_support(vid, pid, hw))
            })
            .unwrap_or_else(|| {
                if sess.as_ref().is_some_and(|s| s.provider == "xreal_webhid") {
                    FirmwareSupport::GuidedWebHid {
                        provider: "xreal_webhid".into(),
                        spec: xreal_1s_spec(),
                    }
                } else {
                    FirmwareSupport::Unsupported
                }
            });

        return FirmwareStatusReport {
            schema: FIRMWARE_SCHEMA_VERSION,
            connected: primary.is_some(),
            bootloader_detected,
            device_count,
            product_name: primary
                .as_ref()
                .map(|d| d.product.clone())
                .or_else(|| sess.as_ref().map(|s| s.model.clone())),
            vendor_id: primary
                .as_ref()
                .map(|d| d.vendor_id.clone())
                .or_else(|| sess.as_ref().map(|s| s.vendor_id.clone())),
            product_id: primary
                .as_ref()
                .map(|d| d.product_id.clone())
                .or_else(|| sess.as_ref().map(|s| s.product_id.clone())),
            usb_path: primary
                .as_ref()
                .map(|d| d.usb_path.clone())
                .or_else(|| sess.as_ref().map(|s| s.device_usb_path.clone())),
            hw_version: sess.as_ref().and_then(|s| s.hw_version.clone()),
            serial_redacted: sess.as_ref().and_then(|s| s.serial_redacted.clone()),
            installed: sess
                .as_ref()
                .map(|s| s.baseline_versions.clone())
                .unwrap_or_default(),
            audio_protocol: sess.as_ref().and_then(|s| s.baseline_audio_protocol.clone()),
            mode_3d: None,
            ultrawide: None,
            support,
            maintenance: maint,
            session,
        };
    }

    let hw_state = if primary.as_ref().is_some_and(|d| !d.bootloader_mode) {
        Some(drivers::query_any_glasses_state().await)
    } else {
        None
    };

    let (support, connected) = match &primary {
        Some(dev) => {
            let vid = u16::from_str_radix(&dev.vendor_id, 16).unwrap_or(0);
            let pid = u16::from_str_radix(&dev.product_id, 16).unwrap_or(0);
            let hw = hw_state.as_ref().and_then(|g| g.hw_version.as_deref());
            (resolve_firmware_support(vid, pid, hw), true)
        }
        None => (FirmwareSupport::Unsupported, false),
    };

    let g = hw_state.as_ref().filter(|g| g.connected);
    FirmwareStatusReport {
        schema: FIRMWARE_SCHEMA_VERSION,
        connected,
        bootloader_detected,
        device_count,
        product_name: g
            .and_then(|g| g.product_name.clone())
            .or_else(|| primary.as_ref().map(|d| d.product.clone())),
        vendor_id: primary.as_ref().map(|d| d.vendor_id.clone()),
        product_id: primary.as_ref().map(|d| d.product_id.clone()),
        usb_path: primary.as_ref().map(|d| d.usb_path.clone()),
        hw_version: g.and_then(|g| g.hw_version.clone()),
        serial_redacted: redact_serial(g.and_then(|g| g.serial_id.as_deref())),
        installed: g.map(VersionTuple::from_glasses).unwrap_or_default(),
        audio_protocol: g.and_then(|g| g.audio_protocol.clone()),
        mode_3d: g.and_then(|g| g.mode_3d),
        ultrawide: g.and_then(|g| g.ultrawide),
        support,
        maintenance: maint,
        session,
    }
}

/// Explicitly check official firmware availability for the currently attached device.
pub async fn check_updates() -> Result<FirmwareCheckReport, String> {
    let status = collect_status().await;
    if status.device_count > 1 {
        return Err(
            "Multiple AR glasses detected. Disconnect extra glasses before checking firmware."
                .into(),
        );
    }
    match &status.support {
        FirmwareSupport::GuidedWebHid { spec, .. } => {
            xreal::fetch_and_compare(spec, &status.installed, status.bootloader_detected).await
        }
        FirmwareSupport::VendorInstructions {
            provider,
            label,
            url,
            summary,
        } => Ok(FirmwareCheckReport {
            schema: FIRMWARE_SCHEMA_VERSION,
            provider: provider.clone(),
            eligible: false,
            update_available: false,
            installed: status.installed.clone(),
            target: VersionTuple::default(),
            installed_label: status.installed.short_sw(),
            target_label: None,
            change_date: None,
            components: Vec::new(),
            changelog: Vec::new(),
            recovery: None,
            official_url: url.clone(),
            recovery_url: None,
            support_url: url.clone(),
            notes: vec![format!("{label}: {summary}")],
        }),
        FirmwareSupport::Unsupported => {
            if !status.connected {
                Err("No supported AR glasses are connected.".into())
            } else {
                Err(format!(
                    "Firmware checks are not supported for {} ({}:{}).",
                    status.product_name.as_deref().unwrap_or("this device"),
                    status.vendor_id.as_deref().unwrap_or("????"),
                    status.product_id.as_deref().unwrap_or("????"),
                ))
            }
        }
    }
}

/// Return the official brand display name for known VIDs.
pub fn brand_for_vid(vid: u16) -> GlassesBrand {
    match vid {
        xreal_x1::VID_XREAL => GlassesBrand::Xreal,
        0x35ca => GlassesBrand::Viture,
        0x04d2 => GlassesBrand::Rokid,
        0x1bbb | 0x3941 => GlassesBrand::RayNeo,
        _ => GlassesBrand::Generic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_support_defaults_to_unsupported_and_gates_1s_strictly() {
        assert_eq!(FirmwareSupport::default(), FirmwareSupport::Unsupported);
        // Unknown device -> Unsupported
        assert_eq!(
            resolve_firmware_support(0x1234, 0x5678, Some("GF_6")),
            FirmwareSupport::Unsupported
        );
        // XREAL Neo (043c) -> Unsupported (not misidentified as XREAL One!)
        assert_eq!(
            resolve_firmware_support(0x3318, 0x043c, None),
            FirmwareSupport::Unsupported
        );
        // XREAL 1S with validated GF_6 -> GuidedWebHid
        assert!(matches!(
            resolve_firmware_support(0x3318, 0x043e, Some("GF_6")),
            FirmwareSupport::GuidedWebHid { .. }
        ));
        // XREAL 1S with unknown hw_version -> VendorInstructions (safe downgrade of eligibility)
        assert!(matches!(
            resolve_firmware_support(0x3318, 0x043e, None),
            FirmwareSupport::VendorInstructions { .. }
        ));
        // XREAL 1S in U-Boot recovery PID -> GuidedWebHid (for recovery guidance)
        assert!(matches!(
            resolve_firmware_support(0x3318, 0x043d, None),
            FirmwareSupport::GuidedWebHid { .. }
        ));
        // XREAL One / One Pro / VITURE / RayNeo / Rokid -> VendorInstructions
        for (vid, pid) in [
            (0x3318, 0x0438),
            (0x3318, 0x0436),
            (0x3318, 0x0432),
            (0x35ca, 0x101d),
            (0x1bbb, 0xaf50),
            (0x04d2, 0x162d),
        ] {
            assert!(
                matches!(
                    resolve_firmware_support(vid, pid, None),
                    FirmwareSupport::VendorInstructions { .. }
                ),
                "expected VendorInstructions for {vid:04x}:{pid:04x}"
            );
        }
    }

    #[test]
    fn serial_redaction_and_short_version_work() {
        assert_eq!(redact_serial(Some("H609Z00262")).as_deref(), Some("****0262"));
        assert_eq!(redact_serial(Some("1234")).as_deref(), Some("****"));
        assert_eq!(redact_serial(Some("")), None);
        assert_eq!(redact_serial(None), None);
        assert_eq!(short_version_label("1.9.1.20260914175625"), "1.9.1");
        assert_eq!(short_version_label("2.1.0.20261111160643"), "2.1.0");
    }
}
