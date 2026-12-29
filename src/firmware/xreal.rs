//! Read-only XREAL official OTA manifest client and strict version comparator.
//!
//! Security & privacy invariants:
//! - HTTPS-only (`https://app-api.xreal.com/api/nebula/v1/isc/device/package`), TLS >= 1.2.
//! - User-initiated only; NEVER sends device serial numbers (`x-nr-sn` omitted).
//! - NEVER downloads `.bin` firmware images or executes firmware writes.
//! - Sanitizes remote changelog strings before returning them to the UI.

use crate::firmware::{
    ChangelogEntry, ComponentDiff, ComponentStatus, FIRMWARE_SCHEMA_VERSION, FirmwareCheckReport,
    RecoveryInfo, VersionTuple, XrealFirmwareSpec, short_version_label,
};
use serde::Deserialize;
use tokio::process::Command;

const XREAL_OTA_ENDPOINT: &str = "https://app-api.xreal.com/api/nebula/v1/isc/device/package";
const PKG_NORMAL: &str = "ai.nreal.web";
const PKG_RECOVERY: &str = "com.xreal.web.recovery";

#[derive(Debug, Deserialize)]
struct ApiEnvelope {
    code: i64,
    success: bool,
    data: Option<ApiPackageData>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiPackageData {
    hardware_code: String,
    #[serde(default)]
    files: Vec<ApiFileEntry>,
    #[serde(default)]
    change_date: Option<String>,
    #[serde(default)]
    change_log: Option<std::collections::HashMap<String, Vec<ApiChangelogItem>>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiFileEntry {
    file_type: String,
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    is_require: bool,
}

#[derive(Debug, Deserialize)]
struct ApiChangelogItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    features: String,
}

/// Fetch both normal and recovery manifests from XREAL's official HTTPS API and build
/// a validated, sanitized comparison report.
pub async fn fetch_and_compare(
    spec: &XrealFirmwareSpec,
    installed: &VersionTuple,
    bootloader_detected: bool,
) -> Result<FirmwareCheckReport, String> {
    let normal_raw = fetch_manifest_json(PKG_NORMAL, spec.hardware_code).await?;
    let recovery_raw = fetch_manifest_json(PKG_RECOVERY, spec.hardware_code).await.ok();
    build_check_report(
        spec,
        installed,
        bootloader_detected,
        &normal_raw,
        recovery_raw.as_deref(),
    )
}

async fn fetch_manifest_json(package_name: &str, hardware_code: u32) -> Result<String, String> {
    let url = format!(
        "{XREAL_OTA_ENDPOINT}?packageName={package_name}&hardwareCode={hardware_code}&versionCode=1"
    );
    let out = Command::new("curl")
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "6",
            "--max-time",
            "12",
            "--silent",
            "--show-error",
            "--fail",
            &url,
        ])
        .output()
        .await
        .map_err(|e| format!("Failed to launch curl for firmware check: {e}"))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("Firmware manifest request failed (exit {})", out.status)
        } else {
            format!("Firmware manifest request failed: {err}")
        });
    }
    String::from_utf8(out.stdout).map_err(|e| format!("Invalid UTF-8 in OTA manifest: {e}"))
}

/// Pure, testable manifest validator and version comparator.
pub fn build_check_report(
    spec: &XrealFirmwareSpec,
    installed: &VersionTuple,
    bootloader_detected: bool,
    normal_json: &str,
    recovery_json: Option<&str>,
) -> Result<FirmwareCheckReport, String> {
    let normal = parse_and_validate_manifest(normal_json, spec.hardware_code)?;
    let target = extract_versions(&normal)?;

    let mcu_status = compare_component("mcu", installed.system_version.as_deref(), target.system_version.as_deref());
    let dsp_status = compare_component("dsp", installed.dsp_version.as_deref(), target.dsp_version.as_deref());
    let pilot_status = compare_component("pilot", installed.sw_version.as_deref(), target.sw_version.as_deref());

    let components = vec![
        ComponentDiff {
            component: "pilot".into(),
            label: "Firmware (Pilot)".into(),
            installed: installed.sw_version.clone(),
            target: target.sw_version.clone(),
            status: pilot_status,
            required: is_required(&normal, "pilot"),
        },
        ComponentDiff {
            component: "mcu".into(),
            label: "System (SoC)".into(),
            installed: installed.system_version.clone(),
            target: target.system_version.clone(),
            status: mcu_status,
            required: is_required(&normal, "mcu"),
        },
        ComponentDiff {
            component: "dsp".into(),
            label: "DSP".into(),
            installed: installed.dsp_version.clone(),
            target: target.dsp_version.clone(),
            status: dsp_status,
            required: is_required(&normal, "dsp"),
        },
    ];

    let update_available = components
        .iter()
        .any(|c| c.status == ComponentStatus::UpdateAvailable);

    let changelog = extract_english_changelog(&normal);

    let recovery = recovery_json
        .and_then(|raw| parse_and_validate_manifest(raw, spec.hardware_code).ok())
        .and_then(|rec| {
            let rec_ver = extract_versions(&rec).ok()?;
            let version_label = rec_ver
                .short_sw()
                .unwrap_or_else(|| "recovery build".into());
            let restores_installed = installed.sw_version.is_some()
                && installed.sw_version == rec_ver.sw_version
                && installed.system_version == rec_ver.system_version;
            let notice = if restores_installed {
                format!(
                    "Official recovery flashes {version_label} and erases user data on the glasses."
                )
            } else {
                let cur = installed
                    .short_sw()
                    .unwrap_or_else(|| "your current build".into());
                format!(
                    "Official recovery flashes {version_label} and erases user data on the glasses. Version {cur} cannot be restored through XREAL's web portal."
                )
            };
            Some(RecoveryInfo {
                url: spec.recovery_url.clone(),
                version_label,
                versions: rec_ver,
                change_date: rec.change_date.clone(),
                wipes_user_data: true,
                restores_installed_version: restores_installed,
                notice,
            })
        });

    let mut notes = Vec::new();
    if bootloader_detected {
        notes.push(
            "Glasses are currently in U-Boot bootloader mode (3318:043d). Use XREAL's official recovery portal.".into(),
        );
    }
    if dsp_status == ComponentStatus::UpdateAvailable {
        notes.push(
            "This release updates DSP firmware too. Test stereo audio after updating and check OSD UAC audio mode.".into(),
        );
    }
    notes.push(
        "Full-SBS 3D EDID remains 3840×1080@60Hz in official v2.1.0 (REAL 3D 2D→3D runs at 60 fps).".into(),
    );

    Ok(FirmwareCheckReport {
        schema: FIRMWARE_SCHEMA_VERSION,
        provider: "xreal_webhid".into(),
        eligible: true,
        update_available,
        installed: installed.clone(),
        target: target.clone(),
        installed_label: installed.short_sw(),
        target_label: target.short_sw(),
        change_date: normal.change_date.map(|d| sanitize_text(&d, 40)),
        components,
        changelog,
        recovery,
        official_url: spec.updater_url.clone(),
        recovery_url: Some(spec.recovery_url.clone()),
        support_url: spec.support_url.clone(),
        notes,
    })
}

fn parse_and_validate_manifest(raw: &str, expected_hw_code: u32) -> Result<ApiPackageData, String> {
    let env: ApiEnvelope =
        serde_json::from_str(raw).map_err(|e| format!("Malformed OTA manifest JSON: {e}"))?;
    if !env.success || env.code != 200 {
        return Err(format!(
            "XREAL OTA API returned error status (code={}, success={})",
            env.code, env.success
        ));
    }
    let data = env
        .data
        .ok_or_else(|| "XREAL OTA manifest missing `data` payload".to_string())?;
    if data.hardware_code.trim() != expected_hw_code.to_string() {
        return Err(format!(
            "OTA manifest hardwareCode mismatch: expected {expected_hw_code}, got '{}'",
            data.hardware_code
        ));
    }
    if data.files.is_empty() {
        return Err("XREAL OTA manifest contained no firmware components".into());
    }
    Ok(data)
}

fn extract_versions(data: &ApiPackageData) -> Result<VersionTuple, String> {
    let find = |kind: &str| -> Option<String> {
        data.files
            .iter()
            .find(|f| f.file_type.eq_ignore_ascii_case(kind))
            .map(|f| {
                let v = f.version.trim();
                if !v.is_empty() {
                    v.to_string()
                } else {
                    f.file_name
                        .trim()
                        .trim_end_matches(".bin")
                        .trim_start_matches("pilot_")
                        .to_string()
                }
            })
            .filter(|v| !v.is_empty())
    };
    let mcu = find("mcu").ok_or_else(|| "OTA manifest missing required `mcu` entry".to_string())?;
    let dsp = find("dsp").ok_or_else(|| "OTA manifest missing required `dsp` entry".to_string())?;
    let pilot =
        find("pilot").ok_or_else(|| "OTA manifest missing required `pilot` entry".to_string())?;

    if !valid_soc_version(&mcu) {
        return Err(format!("Unexpected SoC version format in manifest: '{mcu}'"));
    }
    if !valid_dsp_version(&dsp) {
        return Err(format!("Unexpected DSP version format in manifest: '{dsp}'"));
    }
    if !valid_pilot_version(&pilot) {
        return Err(format!(
            "Unexpected Pilot version format in manifest: '{pilot}'"
        ));
    }
    Ok(VersionTuple {
        sw_version: Some(pilot),
        system_version: Some(mcu),
        dsp_version: Some(dsp),
    })
}

fn is_required(data: &ApiPackageData, kind: &str) -> bool {
    data.files
        .iter()
        .find(|f| f.file_type.eq_ignore_ascii_case(kind))
        .map(|f| f.is_require)
        .unwrap_or(true)
}

fn extract_english_changelog(data: &ApiPackageData) -> Vec<ChangelogEntry> {
    let Some(map) = &data.change_log else {
        return Vec::new();
    };
    let Some(items) = map.get("en") else {
        return Vec::new();
    };
    items
        .iter()
        .take(12)
        .filter_map(|item| {
            let title = sanitize_text(&item.title, 80);
            let features: Vec<String> = item
                .features
                .lines()
                .map(|l| sanitize_text(l, 260))
                .filter(|l| !l.is_empty())
                .take(8)
                .collect();
            if title.is_empty() && features.is_empty() {
                None
            } else {
                Some(ChangelogEntry { title, features })
            }
        })
        .collect()
}

/// Strip control characters / HTML angle brackets from remote untrusted strings.
pub fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if in_tag => {
                let _ = c;
            }
            c if c.is_control() && c != ' ' => out.push(' '),
            c => out.push(c),
        }
    }
    let collapsed: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed: String = collapsed.chars().take(max_chars).collect();
    trimmed.trim().to_string()
}

/// Format check matching XREAL's own `regexSoc` (`^15\.1\.\d{2}\.\d{3}_\d{8}$`).
pub fn valid_soc_version(v: &str) -> bool {
    let Some((ver, date)) = v.trim().split_once('_') else {
        return false;
    };
    let parts: Vec<&str> = ver.split('.').collect();
    parts.len() == 4
        && parts[0] == "15"
        && parts[1] == "1"
        && parts[2].len() == 2
        && parts[2].chars().all(|c| c.is_ascii_digit())
        && parts[3].len() == 3
        && parts[3].chars().all(|c| c.is_ascii_digit())
        && date.len() == 8
        && date.chars().all(|c| c.is_ascii_digit())
}

/// Format check matching XREAL's own `regexDsp` (`^15\.A\.\d{2}\.\d{3}_\d{8}$`).
pub fn valid_dsp_version(v: &str) -> bool {
    let Some((ver, date)) = v.trim().split_once('_') else {
        return false;
    };
    let parts: Vec<&str> = ver.split('.').collect();
    parts.len() == 4
        && parts[0] == "15"
        && parts[1] == "A"
        && parts[2].len() == 2
        && parts[2].chars().all(|c| c.is_ascii_digit())
        && parts[3].len() == 3
        && parts[3].chars().all(|c| c.is_ascii_digit())
        && date.len() == 8
        && date.chars().all(|c| c.is_ascii_digit())
}

/// Format check matching XREAL's `comparePilotVersions` (`^\d+\.\d+\.\d+\.\d{8,}$`).
pub fn valid_pilot_version(v: &str) -> bool {
    let parts: Vec<&str> = v.trim().split('.').collect();
    parts.len() == 4
        && parts[0..3]
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        && parts[3].len() >= 8
        && parts[3].chars().all(|c| c.is_ascii_digit())
}

/// Compare installed vs target component using XREAL's exact comparison rules.
pub fn compare_component(
    component: &str,
    installed: Option<&str>,
    target: Option<&str>,
) -> ComponentStatus {
    let (Some(cur), Some(tgt)) = (installed.map(str::trim), target.map(str::trim)) else {
        return ComponentStatus::Unknown;
    };
    if cur.is_empty() || tgt.is_empty() {
        return ComponentStatus::Unknown;
    }
    if cur == tgt {
        return ComponentStatus::UpToDate;
    }
    match component {
        "pilot" => compare_pilot(cur, tgt),
        "mcu" => {
            if !valid_soc_version(cur) || !valid_soc_version(tgt) {
                return ComponentStatus::Unknown;
            }
            if cur < tgt {
                ComponentStatus::UpdateAvailable
            } else {
                ComponentStatus::InstalledNewer
            }
        }
        "dsp" => {
            if !valid_dsp_version(cur) || !valid_dsp_version(tgt) {
                return ComponentStatus::Unknown;
            }
            if cur < tgt {
                ComponentStatus::UpdateAvailable
            } else {
                ComponentStatus::InstalledNewer
            }
        }
        _ => ComponentStatus::Unknown,
    }
}

fn compare_pilot(cur: &str, tgt: &str) -> ComponentStatus {
    if !valid_pilot_version(cur) || !valid_pilot_version(tgt) {
        return ComponentStatus::Unknown;
    }
    let cp: Vec<&str> = cur.split('.').collect();
    let tp: Vec<&str> = tgt.split('.').collect();
    for i in 0..3 {
        let a = cp[i].parse::<u64>().unwrap_or(0);
        let b = tp[i].parse::<u64>().unwrap_or(0);
        if a < b {
            return ComponentStatus::UpdateAvailable;
        }
        if a > b {
            return ComponentStatus::InstalledNewer;
        }
    }
    let width = cp[3].len().max(tp[3].len());
    let ca = format!("{:0<width$}", cp[3]);
    let tb = format!("{:0<width$}", tp[3]);
    match ca.cmp(&tb) {
        std::cmp::Ordering::Less => ComponentStatus::UpdateAvailable,
        std::cmp::Ordering::Greater => ComponentStatus::InstalledNewer,
        std::cmp::Ordering::Equal => ComponentStatus::UpToDate,
    }
}

/// Format a human summary line like `"1.9.1 -> 2.1.0"`.
pub fn format_transition(installed: &VersionTuple, target: &VersionTuple) -> String {
    let a = installed
        .sw_version
        .as_deref()
        .map(short_version_label)
        .unwrap_or_else(|| "?".into());
    let b = target
        .sw_version
        .as_deref()
        .map(short_version_label)
        .unwrap_or_else(|| "?".into());
    format!("{a} → {b}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmware::xreal_1s_spec;

    const NORMAL_FIXTURE: &str = r#"{
      "code": 200,
      "success": true,
      "data": {
        "hardwareCode": "9",
        "changeDate": "2026-11-23 08:00:00",
        "files": [
          {"fileName": "15.1.03.714_20261119.bin", "fileType": "mcu", "isRequire": true, "version": "15.1.03.714_20261119"},
          {"fileName": "15.A.01.103_20260710.bin", "fileType": "dsp", "isRequire": true, "version": "15.A.01.103_20260710"},
          {"fileName": "pilot_2.1.0.20261111160643.bin", "fileType": "pilot", "isRequire": true, "version": "2.1.0.20261111160643"}
        ],
        "changeLog": {
          "en": [
            {"title": "REAL 3D", "features": "<b>60 fps</b>\nSmoother depth"}
          ]
        }
      }
    }"#;

    const RECOVERY_FIXTURE: &str = r#"{
      "code": 200,
      "success": true,
      "data": {
        "hardwareCode": "9",
        "changeDate": "2026-08-18 08:00:00",
        "files": [
          {"fileName": "15.1.03.165_20260105.bin", "fileType": "mcu", "isRequire": true, "version": "15.1.03.165_20260105"},
          {"fileName": "15.A.01.097_20250430.bin", "fileType": "dsp", "isRequire": true, "version": "15.A.01.097_20250430"},
          {"fileName": "pilot_1.8.1.20260104104114.bin", "fileType": "pilot", "isRequire": true, "version": "1.8.1.20260104104114"}
        ]
      }
    }"#;

    #[test]
    fn compares_real_1s_191_against_210_and_discloses_181_recovery() {
        let installed = VersionTuple {
            sw_version: Some("1.9.1.20260914175625".into()),
            system_version: Some("15.1.03.603_20260914".into()),
            dsp_version: Some("15.A.01.097_20250430".into()),
        };
        let rep = build_check_report(
            &xreal_1s_spec(),
            &installed,
            false,
            NORMAL_FIXTURE,
            Some(RECOVERY_FIXTURE),
        )
        .unwrap();
        assert!(rep.update_available);
        assert_eq!(rep.installed_label.as_deref(), Some("1.9.1"));
        assert_eq!(rep.target_label.as_deref(), Some("2.1.0"));
        assert!(rep
            .components
            .iter()
            .all(|c| c.status == ComponentStatus::UpdateAvailable));
        assert_eq!(rep.changelog[0].features[0], "60 fps");
        let rec = rep.recovery.expect("recovery info");
        assert_eq!(rec.version_label, "1.8.1");
        assert!(rec.wipes_user_data);
        assert!(!rec.restores_installed_version);
        assert!(rec.notice.contains("1.9.1"));
    }

    #[test]
    fn detects_up_to_date_and_rejects_wrong_hardware_code() {
        let installed = VersionTuple {
            sw_version: Some("2.1.0.20261111160643".into()),
            system_version: Some("15.1.03.714_20261119".into()),
            dsp_version: Some("15.A.01.103_20260710".into()),
        };
        let rep = build_check_report(&xreal_1s_spec(), &installed, false, NORMAL_FIXTURE, None).unwrap();
        assert!(!rep.update_available);
        assert!(rep.components.iter().all(|c| c.status == ComponentStatus::UpToDate));

        let wrong = NORMAL_FIXTURE.replace("\"hardwareCode\": \"9\"", "\"hardwareCode\": \"7\"");
        assert!(build_check_report(&xreal_1s_spec(), &installed, false, &wrong, None).is_err());
    }

    #[test]
    fn version_validators_and_sanitizer_reject_garbage() {
        assert!(valid_soc_version("15.1.03.714_20261119"));
        assert!(!valid_soc_version("13.0.4"));
        assert!(valid_dsp_version("15.A.01.103_20260710"));
        assert!(!valid_dsp_version("15.B.01.103_20260710"));
        assert!(valid_pilot_version("2.1.0.20261111160643"));
        assert!(!valid_pilot_version("2.1.0"));
        assert_eq!(sanitize_text("<script>alert(1)</script>Hello\n\tWorld", 64), "alert(1)Hello World");
    }
}
