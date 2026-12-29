//! States to draw without glasses: `holos-panel --scene worn --snap out.png`.

use serde_json::json;

use crate::model::{
    Acoustic, Config, Display, FirmwareCheck, FirmwarePreflight, FirmwareStatus, FirmwareVerify,
    GestureState, Glasses, Hands, Live, Profiles, TrackedHand,
};
use crate::state::{Out, State, Tab};
use crate::system::{Answer, First};
use crate::theme::Palette;

pub const ALL: &[(&str, fn(&mut State))] = &[
    ("worn", |s| *s = worn(Tab::Glasses)),
    ("worn-desktop", |s| *s = worn(Tab::Desktop)),
    ("worn-profiles", |s| *s = worn(Tab::Profiles)),
    ("worn-automation", |s| *s = worn(Tab::Automation)),
    ("worn-sensors", |s| *s = worn(Tab::Sensors)),
    ("ultrawide", |s| {
        *s = worn(Tab::Glasses);
        let g = s.glasses.as_mut().expect("plugged in");
        (g.ultrawide, g.dimmer, g.color_temp, g.brightness) = (Some(true), Some("clear".into()), Some(1), Some(5));
    }),
    ("3d", |s| {
        *s = worn(Tab::Glasses);
        let g = s.glasses.as_mut().expect("plugged in");
        (g.mode_3d, g.dimmer, g.screen_size_pct) = (Some(true), Some("theater".into()), Some(125));
    }),
    ("locked", |s| {
        *s = worn(Tab::Glasses);
        s.config.as_mut().expect("read").assume("glasses_control.enabled", false);
    }),
    ("old-firmware", |s| {
        *s = worn(Tab::Glasses);
        let g = s.glasses.as_mut().expect("plugged in");
        (g.screen_size_pct, g.screen_distance_m, g.screen_diagonal_in) = (None, None, None);
    }),
    ("deleting", |s| {
        *s = worn(Tab::Profiles);
        s.deleting = Some("current".into());
        s.name = rune::TextEdit::new("Train");
    }),
    ("no-profiles", |s| {
        *s = worn(Tab::Profiles);
        s.profiles = Some(Profiles::default());
    }),
    ("unplugged", |s| *s = unplugged(Tab::Glasses)),
    ("unplugged-desktop", |s| *s = unplugged(Tab::Desktop)),
    ("unplugged-sensors", |s| *s = unplugged(Tab::Sensors)),
    ("hands-off", |s| *s = worn(Tab::Hands)),
    ("hands-active", |s| *s = with_hands(worn(Tab::Hands), pinching())),
    ("hands-standalone", |s| *s = with_hands(unplugged(Tab::Hands), pointing())),
    ("hands-spatial", |s| {
        *s = with_hands(unplugged(Tab::Hands), zooming());
        s.config.as_mut().expect("read").assume("hands.mode", "spatial");
    }),
    ("hands-waiting", |s| {
        *s = with_hands(unplugged(Tab::Hands), camera(json!({"sleeping": true, "fps": 5.0})));
    }),
    ("hands-no-models", |s| {
        let why = "Hand tracking ONNX models not downloaded yet. Run `holos hands setup`.";
        let broken = json!({"active": false, "source": "none", "fps": 0.0, "models_ready": false, "error": why});
        *s = with_hands(unplugged(Tab::Hands), camera(broken));
    }),
    ("hands-no-daemon", |s| {
        *s = unplugged(Tab::Hands);
        s.live = None;
    }),
    ("acoustic-off", |s| *s = unplugged(Tab::Acoustic)),
    ("acoustic-active", |s| {
        *s = with_acoustic(
            unplugged(Tab::Acoustic),
            mic(json!({
                "level_db": -28.0,
                "noise_floor_db": -58.0,
                "profile_sounds": ["click", "pop"],
                "profile_classes": [
                    {"name": "click", "negative": false, "sustained": false, "sample_count": 10, "consistency_pct": 91},
                    {"name": "pop", "negative": false, "sustained": false, "sample_count": 10, "consistency_pct": 88},
                    {"name": "keyboard", "negative": true, "sustained": false, "sample_count": 12, "consistency_pct": 84}
                ],
                "last_trigger": {
                    "sound": "double_click",
                    "confidence": 0.91,
                    "latency_ms": 26,
                    "ts_ms": 1000,
                    "action": "Next workspace"
                }
            })),
        );
    }),
    ("acoustic-calibrating", |s| {
        *s = with_acoustic(
            unplugged(Tab::Acoustic),
            mic(json!({
                "level_db": -22.0,
                "noise_floor_db": -57.0,
                "profile_sounds": ["click"],
                "profile_classes": [
                    {"name": "click", "negative": false, "sustained": false, "sample_count": 10, "consistency_pct": 91}
                ],
                "calibration": {
                    "sound": "pop",
                    "negative": false,
                    "sustained": false,
                    "stage": "recording",
                    "collected": 4,
                    "target": 10,
                    "consistency_pct": 90,
                    "message": "Make a clean lip pop — 6 left",
                    "last_sample": "#4/10 · 30 ms · 890 Hz · +41 dB"
                }
            })),
        );
    }),
    ("acoustic-hold", |s| {
        *s = with_acoustic(
            unplugged(Tab::Acoustic),
            mic(json!({
                "mode": "spatial",
                "level_db": -24.0,
                "noise_floor_db": -56.0,
                "active_hold": "hiss",
                "hold_duration_ms": 340
            })),
        );
        s.config.as_mut().expect("read").assume("acoustic.mode", "spatial");
    }),
    ("acoustic-error", |s| {
        *s = with_acoustic(
            unplugged(Tab::Acoustic),
            mic(json!({"active": false, "listening": false, "source": "none", "error": "PipeWire unavailable"})),
        );
    }),
    ("acoustic-no-daemon", |s| {
        *s = unplugged(Tab::Acoustic);
        s.live = None;
    }),
    ("viture", |s| *s = viture(Tab::Glasses)),
    ("viture-sensors", |s| *s = viture(Tab::Sensors)),
    ("fw-available", |s| *s = fw_available()),
    ("fw-review-blocked", |s| *s = fw_review_blocked()),
    ("fw-review-ready", |s| *s = fw_review_ready()),
    ("fw-maintenance", |s| *s = fw_maintenance()),
    ("fw-verified", |s| *s = fw_verified()),
    ("fw-recovery-needed", |s| *s = fw_recovery_needed()),
    ("no-daemon", |s| {
        *s = unplugged(Tab::Sensors);
        s.live = None;
    }),
    ("error", |s| {
        *s = worn(Tab::Glasses);
        s.show_toast("glasses control failed: status 5001 (busy)", true);
    }),
    ("said", |s| {
        *s = worn(Tab::Profiles);
        s.show_toast("Holo applied", false);
    }),
];

pub fn blank() -> State {
    State::new(First::default(), Out::Kept(Vec::new()), Tab::default())
}

fn read<T: serde::de::DeserializeOwned>(v: serde_json::Value) -> T {
    serde_json::from_value(v).expect("as the commands print it")
}

/// `HOLOS_PANEL_COLORS`, or `XREAL_PANEL_COLORS` as before, names a saved
/// `omarchy theme color --all`, to draw in another theme.
fn palette() -> Option<Palette> {
    let file = std::env::var_os("HOLOS_PANEL_COLORS").or_else(|| std::env::var_os("XREAL_PANEL_COLORS"))?;
    Some(Palette::parse(&std::fs::read_to_string(file).ok()?))
}

fn state(tab: Tab, glasses: Glasses, display: Display, live: Live) -> State {
    let answers = vec![
        Answer::Glasses(glasses),
        Answer::Display(display),
        Answer::Config(Config(config())),
        Answer::Profiles(read(profiles())),
    ];
    let mut s = State::new(First { palette: palette(), answers }, Out::Kept(Vec::new()), tab);
    s.live = Some(live);
    s
}

pub fn unplugged(tab: Tab) -> State {
    let display = read(json!({"connected": false, "laptop": "on", "mirror": "off", "auto": "on"}));
    let live = Live { hands: Some(read(camera_off())), acoustic: Some(read(mic_off())), ..Live::default() };
    state(tab, Glasses::default(), display, live)
}

/// Glasses that can do little more than show a picture.
pub fn viture(tab: Tab) -> State {
    let mut s = worn(tab);
    let glasses = json!({"connected": true, "product_name": "VITURE Pro", "dimmer": "shade", "mode_3d": false});
    s.glasses = Some(read(glasses));
    s.fw_status = Some(read(json!({
        "connected": true, "bootloader_detected": false, "device_count": 1,
        "product_name": "VITURE Pro", "vendor_id": "35ca", "product_id": "101d",
        "support": {
            "kind": "vendor_instructions",
            "provider": "viture",
            "label": "VITURE Firmware Updater",
            "url": "https://www.viture.com/en-US/firmware/update",
            "summary": "Use VITURE's official Chrome WebHID updater and recalibrate after updating."
        }
    })));
    s.live.as_mut().expect("the daemon runs").device = Some(read(json!({
        "product": "VITURE Pro", "brand": "viture", "transport": "usb_hid", "driver": "viture_hid",
        "interface": "usb:35ca:101d", "peer": "hid://35ca:101d", "imu_hz": 240.0,
        "capabilities": {"dof": 3, "has_imu": true, "has_brightness": false, "has_dimmer": true,
            "has_color_temp": false, "has_ultrawide": false, "has_stabilizer": false, "has_mode_3d": true,
            "has_screen_size": false, "has_screen_distance": false, "has_auto_shutdown": false,
            "has_proximity_sleep": false, "has_recenter": false}
    })));
    s
}

/// `hands` as the daemon sends it while the camera is off.
fn camera_off() -> serde_json::Value {
    json!({"enabled": false, "active": false, "mode": "desktop", "source": "none", "fps": 0.0, "sleeping": false,
        "models_ready": true, "hands": [], "gesture": {"kind": "none", "cursor": [0.5, 0.5]}})
}

/// The same while it is on, but for what is given.
pub fn camera(but: serde_json::Value) -> Hands {
    let mut all = camera_off();
    let on = json!({"enabled": true, "active": true, "source": "/dev/video0", "fps": 24.8});
    for more in [on, but] {
        for (key, value) in more.as_object().expect("fields") {
            all[key] = value.clone();
        }
    }
    read(all)
}

pub fn with_hands(mut s: State, hands: Hands) -> State {
    s.config.as_mut().expect("read").assume("hands.enabled", hands.enabled);
    s.live.as_mut().expect("the daemon runs").hands = Some(hands);
    s
}

fn mic_off() -> serde_json::Value {
    json!({
        "enabled": false, "active": false, "mode": "desktop", "source": "none", "listening": false,
        "noise_floor_db": -65.0, "level_db": -96.0, "profile_sounds": [], "hold_duration_ms": 0
    })
}

pub fn mic(but: serde_json::Value) -> Acoustic {
    let mut all = mic_off();
    let on = json!({"enabled": true, "active": true, "listening": true, "source": "omarchy_asahi_mic (pipewire-pulse)"});
    for more in [on, but] {
        for (key, value) in more.as_object().expect("fields") {
            all[key] = value.clone();
        }
    }
    read(all)
}

pub fn with_acoustic(mut s: State, acoustic: Acoustic) -> State {
    s.config.as_mut().expect("read").assume("acoustic.enabled", acoustic.enabled);
    s.live.as_mut().expect("the daemon runs").acoustic = Some(acoustic);
    s
}

/// A right hand with its fingers up, as the camera's mirrored picture shows it: across and down
/// from the wrist, in widths of the palm. A line for the wrist, and then for each finger.
#[rustfmt::skip]
const OPEN: [[f32; 2]; 21] = [
    [0.00, 0.00],
    [-0.42, -0.22], [-0.74, -0.58], [-0.98, -0.90], [-1.18, -1.18],
    [-0.42, -1.12], [-0.52, -1.66], [-0.57, -2.00], [-0.61, -2.30],
    [-0.10, -1.20], [-0.12, -1.82], [-0.13, -2.21], [-0.14, -2.53],
    [0.20, -1.12], [0.26, -1.70], [0.30, -2.05], [0.33, -2.35],
    [0.46, -0.94], [0.60, -1.36], [0.68, -1.62], [0.75, -1.86],
];

/// Thumb and index finger together.
#[rustfmt::skip]
const PINCH: [(usize, [f32; 2]); 6] = [
    (2, [-0.72, -0.62]), (3, [-0.88, -1.04]), (4, [-0.86, -1.42]),
    (6, [-0.72, -1.62]), (7, [-0.92, -1.66]), (8, [-0.98, -1.50]),
];

/// The others in a fist.
#[rustfmt::skip]
const POINT: [(usize, [f32; 2]); 11] = [
    (3, [-0.60, -0.92]), (4, [-0.28, -0.98]),
    (10, [-0.12, -1.48]), (11, [-0.10, -1.16]), (12, [-0.08, -0.92]),
    (14, [0.22, -1.40]), (15, [0.20, -1.10]), (16, [0.18, -0.88]),
    (18, [0.50, -1.18]), (19, [0.46, -0.94]), (20, [0.42, -0.76]),
];

/// A hand like that at a wrist, with the joints in `bent` elsewhere.
fn hand(id: u32, wrist: [f32; 2], left: bool, bent: &[(usize, [f32; 2])]) -> TrackedHand {
    const PALM: f32 = 0.15;
    let mut joints = OPEN;
    for (i, at) in bent {
        joints[*i] = *at;
    }
    let side = if left { -1.0 } else { 1.0 };
    // The picture is 4:3, so the same length is more of its height.
    let place = |[x, y]: [f32; 2]| [wrist[0] + side * x * PALM, wrist[1] + y * PALM * 4.0 / 3.0, 0.0];
    TrackedHand {
        id,
        handedness: if left { "left" } else { "right" }.into(),
        confidence: 0.97,
        landmarks: joints.into_iter().map(place).collect(),
        palm_center: place([0.0, -0.7]),
        palm_width: PALM,
        pinch_ratio: 1.2,
        ..TrackedHand::default()
    }
}

fn gesture(kind: &str, active: bool, cursor: [f32; 2], dwell_progress: f32) -> GestureState {
    GestureState { kind: kind.into(), active, cursor, dwell_progress, ..GestureState::default() }
}

pub fn pinching() -> Hands {
    let right = TrackedHand { pinched: true, pinch_ratio: 0.28, ..hand(1, [0.56, 0.80], false, &PINCH) };
    let [x, y, _] = right.palm_center;
    Hands { hands: vec![right], gesture: gesture("pinch_drag", true, [x, y], 0.0), ..camera(json!({})) }
}

pub fn pointing() -> Hands {
    let right = TrackedHand { pointing: true, ..hand(1, [0.52, 0.78], false, &POINT) };
    let [x, y, _] = right.landmarks[8];
    Hands { hands: vec![right], gesture: gesture("point_dwell", false, [x, y], 0.64), ..camera(json!({})) }
}

pub fn zooming() -> Hands {
    let pinched = |h| TrackedHand { pinched: true, pinch_ratio: 0.28, ..h };
    let hands = vec![pinched(hand(1, [0.76, 0.80], false, &PINCH)), pinched(hand(2, [0.24, 0.80], true, &PINCH))];
    Hands { hands, gesture: gesture("two_hand_zoom", true, [0.5, 0.6], 0.0), ..camera(json!({"mode": "spatial"})) }
}

pub fn worn(tab: Tab) -> State {
    let glasses = read(json!({
        "connected": true, "product_name": "XREAL 1S", "sw_version": "1.9.1.20260914175625", "system_version": "13.0.4",
        "hw_version": "GF_6", "dsp_version": "2.4.1", "serial_id": "1S0000000000", "brightness": 7, "brightness_levels": 10,
        "dimmer": "shade", "dimmer_levels": 3, "dimmer_raw": 128, "color_temp": 4, "color_temp_levels": 9,
        "screen_size_pct": 100, "screen_size_min_pct": 80, "screen_size_max_pct": 130, "screen_distance_m": 4.0,
        "screen_distance_min_m": 1.0, "screen_distance_max_m": 10.0, "screen_diagonal_in": 171, "ultrawide": false,
        "stabilizer": true, "mode_3d": false, "auto_shutdown": "10m", "auto_shutdown_secs": 600, "proximity_sleep": true,
        "audio_protocol": "UAC", "amp_volume_pct": 65, "chip_temp_c": 46.0
    }));
    let display = read(json!({
        "connected": true, "output": "DP-1", "width": 1920, "height": 1200, "refresh": 120, "scale": 1.25,
        "logical": "1536x960", "aspect": "16:10", "laptop": "off", "mirror": "off", "auto": "on", "ratePref": "max",
        "rates": [120, 90, 60]
    }));
    let live = read(json!({
        "connected": true,
        "device": {"product": "XREAL 1S", "interface": "enu1i1", "peer": "169.254.2.1:52998", "imu_hz": 1000.0,
            "brand": "xreal", "transport": "tcp_x1", "driver": "cdc_ncm"},
        "hands": camera_off(),
        "acoustic": mic_off(),
        "worn": {"state": "worn", "confidence": 0.95, "source": "motion", "motion": {
            "gyro_rms": 0.0132, "raw_gyro_rms": 0.0184, "accel_std": 0.0537, "angle_excursion_deg": 0.46,
            "still_secs": 0.0, "upside_down": false}},
        "pose": {"euler_deg": {"yaw": -5.5, "pitch": 9.2, "roll": -11.7},
            "relative_deg": {"yaw": 24.0, "pitch": -0.6, "roll": -1.0}, "temperature_c": 41.5, "calibrated": true}
    }));
    let mut s = state(tab, glasses, display, live);
    s.fw_status = Some(xreal_1s_fw_status(None));
    s
}

fn xreal_1s_fw_status(maint: Option<serde_json::Value>) -> FirmwareStatus {
    let session = maint.as_ref().map(|m| {
        json!({
            "session_id": m["session_id"],
            "phase": m["phase"],
            "hardware_access_blocked": true,
            "model": "XREAL 1S",
            "hw_version": "GF_6",
            "updater_url": "https://www.xreal.com/ota?otaDebug=1",
            "recovery_url": "https://www.xreal.com/ota/recovery?otaDebug=1",
            "recovery_mode": m["phase"] == "recovery_needed",
            "baseline_versions": {
                "sw_version": "1.9.1.20260914175625",
                "system_version": "15.1.03.603_20260914",
                "dsp_version": "15.A.01.097_20250430"
            },
            "expected_versions": {
                "sw_version": "2.1.0.20261111160643",
                "system_version": "15.1.03.714_20261119",
                "dsp_version": "15.A.01.103_20260710"
            }
        })
    });
    read(json!({
        "connected": true,
        "bootloader_detected": false,
        "device_count": 1,
        "product_name": "XREAL 1S",
        "vendor_id": "3318",
        "product_id": "043e",
        "hw_version": "GF_6",
        "installed": {
            "sw_version": "1.9.1.20260914175625",
            "system_version": "15.1.03.603_20260914",
            "dsp_version": "15.A.01.097_20250430"
        },
        "support": {
            "kind": "guided_web_hid",
            "provider": "xreal_webhid",
            "spec": {
                "model": "XREAL 1S",
                "expected_hw_version": "GF_6",
                "vendor_id": "3318",
                "runtime_pid": "043e",
                "bootloader_pid": "043d",
                "updater_url": "https://www.xreal.com/ota?otaDebug=1",
                "recovery_url": "https://www.xreal.com/ota/recovery?otaDebug=1",
                "support_url": "https://www.xreal.com/support"
            }
        },
        "maintenance": maint,
        "session": session
    }))
}

fn xreal_1s_fw_check() -> FirmwareCheck {
    read(json!({
        "provider": "xreal_webhid",
        "eligible": true,
        "update_available": true,
        "installed": {
            "sw_version": "1.9.1.20260914175625",
            "system_version": "15.1.03.603_20260914",
            "dsp_version": "15.A.01.097_20250430"
        },
        "target": {
            "sw_version": "2.1.0.20261111160643",
            "system_version": "15.1.03.714_20261119",
            "dsp_version": "15.A.01.103_20260710"
        },
        "installed_label": "1.9.1",
        "target_label": "2.1.0",
        "change_date": "2026-11-23 08:00:00",
        "components": [
            {"component": "pilot", "label": "Firmware (Pilot)", "installed": "1.9.1.20260914175625", "target": "2.1.0.20261111160643", "status": "update_available", "required": true},
            {"component": "mcu", "label": "System (SoC)", "installed": "15.1.03.603_20260914", "target": "15.1.03.714_20261119", "status": "update_available", "required": true},
            {"component": "dsp", "label": "DSP", "installed": "15.A.01.097_20250430", "target": "15.A.01.103_20260710", "status": "update_available", "required": true}
        ],
        "changelog": [
            {"title": "REAL 3D", "features": ["Optimized REAL 3D real-time 2D-to-3D conversion at 60 fps."]},
            {"title": "OSD 2.0", "features": ["Refreshed OSD layout with quick-panel Screen Size and Distance."]}
        ],
        "recovery": {
            "url": "https://www.xreal.com/ota/recovery?otaDebug=1",
            "version_label": "1.8.1",
            "wipes_user_data": true,
            "restores_installed_version": false,
            "notice": "Official recovery flashes 1.8.1 and erases user data on the glasses. Version 1.9.1 cannot be restored through XREAL's web portal."
        },
        "official_url": "https://www.xreal.com/ota?otaDebug=1",
        "recovery_url": "https://www.xreal.com/ota/recovery?otaDebug=1",
        "support_url": "https://www.xreal.com/support",
        "notes": ["Full-SBS 3D EDID remains 3840×1080@60Hz in official v2.1.0."]
    }))
}

pub fn fw_available() -> State {
    let mut s = worn(Tab::Glasses);
    s.fw_check = Some(xreal_1s_fw_check());
    s
}

pub fn fw_review_blocked() -> State {
    let mut s = fw_available();
    s.fw_open = true;
    s.fw_preflight = Some(read::<FirmwarePreflight>(json!({
        "phase": "blocked",
        "eligible": true,
        "ready": false,
        "provider": "xreal_webhid",
        "host_advisory": "Asahi Linux is an experimental OTA host. macOS/Windows Chrome or Beam Pro is lower risk.",
        "checks": [
            {"id": "power.ac_and_battery", "title": "Power", "severity": "block", "result": "pass", "message": "Connected to power · 85%."},
            {"id": "display.internal", "title": "Laptop display", "severity": "block", "result": "fail", "message": "Laptop display (eDP-1) is off.", "remediation": "Turn on eDP-1 before updating.", "action": "laptop_on"},
            {"id": "usb.bootloader_rule", "title": "Bootloader udev rule", "severity": "block", "result": "fail", "message": "No effective udev rule (< 73) covers bootloader HID 3318:043d.", "remediation": "Install 70-holos-glasses.rules to /etc/udev/rules.d/."}
        ]
    })));
    s
}

pub fn fw_review_ready() -> State {
    let mut s = fw_available();
    s.fw_open = true;
    s.fw_preflight = Some(read::<FirmwarePreflight>(json!({
        "phase": "ready",
        "eligible": true,
        "ready": true,
        "provider": "xreal_webhid",
        "host_advisory": "Asahi Linux is an experimental OTA host. macOS/Windows Chrome or Beam Pro is lower risk.",
        "checks": [
            {"id": "power.ac_and_battery", "title": "Power", "severity": "block", "result": "pass", "message": "Connected to power · 90%."},
            {"id": "display.internal", "title": "Laptop display", "severity": "block", "result": "pass", "message": "Laptop display (eDP-1) is active and awake."},
            {"id": "usb.runtime_hid", "title": "USB HID permissions", "severity": "block", "result": "pass", "message": "Read/write WebHID access confirmed on /dev/hidraw3."},
            {"id": "usb.bootloader_rule", "title": "Bootloader udev rule", "severity": "block", "result": "pass", "message": "Bootloader PID 3318:043d covered by /etc/udev/rules.d/70-holos-glasses.rules."}
        ]
    })));
    s
}

pub fn fw_maintenance() -> State {
    let mut s = fw_available();
    let maint = json!({
        "active": true, "kind": "firmware", "phase": "vendor_updater_open",
        "session_id": "fw-demo-1", "hardware_access_blocked": true
    });
    s.fw_status = Some(xreal_1s_fw_status(Some(maint.clone())));
    s.live.as_mut().unwrap().maintenance = Some(read(maint));
    s.fw_open = true;
    s
}

pub fn fw_verified() -> State {
    let mut s = fw_maintenance();
    let maint = json!({
        "active": true, "kind": "firmware", "phase": "verified",
        "session_id": "fw-demo-1", "hardware_access_blocked": true
    });
    s.fw_status = Some(xreal_1s_fw_status(Some(maint.clone())));
    s.live.as_mut().unwrap().maintenance = Some(read(maint));
    s.fw_verify = Some(read::<FirmwareVerify>(json!({
        "session_id": "fw-demo-1",
        "outcome": "verified",
        "summary": "Verified 2.1.0. IMU tracking, control RPCs, and USB audio look healthy.",
        "audio_sink_found": true,
        "checks": [
            {"id": "verify.usb", "title": "USB runtime mode", "severity": "block", "result": "pass", "message": "Glasses reconnected in runtime mode (3318:043e)."},
            {"id": "verify.imu", "title": "IMU telemetry (port 52998)", "severity": "block", "result": "pass", "message": "IMU verified at 1000 Hz (3000 IMU + 1200 mag reports, 0 dropped bytes)."},
            {"id": "verify.versions", "title": "Firmware versions", "severity": "block", "result": "pass", "message": "All 3 components match target (2.1.0 / 15.1.03.714 / 15.A.01.103)."},
            {"id": "verify.audio_sink", "title": "PipeWire audio sink", "severity": "warn", "result": "pass", "message": "XREAL USB audio sink detected.", "action": "audio_test"}
        ],
        "recovery_url": "https://www.xreal.com/ota/recovery?otaDebug=1",
        "support_url": "https://www.xreal.com/support"
    })));
    s
}

pub fn fw_recovery_needed() -> State {
    let mut s = fw_maintenance();
    let maint = json!({
        "active": true, "kind": "firmware", "phase": "recovery_needed",
        "session_id": "fw-demo-1", "hardware_access_blocked": true
    });
    s.fw_status = Some(xreal_1s_fw_status(Some(maint.clone())));
    s.live.as_mut().unwrap().maintenance = Some(read(maint));
    s.fw_verify = Some(read::<FirmwareVerify>(json!({
        "session_id": "fw-demo-1",
        "outcome": "recovery_needed",
        "summary": "Glasses remained in bootloader mode. Official recovery is required.",
        "audio_sink_found": false,
        "checks": [
            {"id": "verify.usb", "title": "USB runtime mode", "severity": "block", "result": "fail", "message": "Glasses are in U-Boot bootloader mode (3318:043d).", "remediation": "Open XREAL's official recovery portal."}
        ],
        "recovery_url": "https://www.xreal.com/ota/recovery?otaDebug=1",
        "support_url": "https://www.xreal.com/support"
    })));
    s
}

fn config() -> serde_json::Value {
    json!({
        "worn": {"enabled": true, "off_delay_secs": 5.0, "still_gyro_rms": 0.0022, "move_gyro_rms": 0.03},
        "actions": {
            "on_take_off": {"lock_screen": true, "pause_media": true, "laptop_screen_on": true},
            "on_put_on": {"laptop_screen_off_if_auto": true}},
        "idle": {"inhibit_while_worn": true},
        "audio": {"follow_me": true, "switch_mic": false},
        "glasses_control": {"enabled": true},
        "parallax": {"enabled": true, "style": "void_stars", "tracking": "spring", "strength": 1.0, "tile_shadows": true,
            "floating_glass": false, "invert": false, "animate": true, "animation_speed": 0.5},
        "hands": {"enabled": false, "mode": "desktop", "camera_device": "auto", "target_fps": 25,
            "pinch_engage_ratio": 0.45, "keyboard_guard_y": 0.88, "desktop_bindings": {
                "swipe_left": ["hyprctl", "dispatch", "workspace", "r-1"],
                "swipe_right": ["hyprctl", "dispatch", "workspace", "r+1"],
                "swipe_up": ["hyprctl", "dispatch", "togglespecialworkspace"], "swipe_down": [],
                "open_palm_hold": ["playerctl", "play-pause"], "point_dwell": [], "wrist_dial": "auto"}},
        "acoustic": {"enabled": false, "mode": "desktop", "device": "auto", "vad_snr_db": 12.0,
            "double_click_window_ms": 450,
            "typing_guard": true, "speech_guard": true, "builtin_detectors": true,
            "desktop_bindings": {
                "click": [],
                "double_click": ["hyprctl", "dispatch", "hl.dsp.focus({ workspace = \"m+1\" })"],
                "pop": ["omarchy-shell", "-q", "media", "pause"],
                "hiss_start": [], "hiss_end": []}}
    })
}

fn profiles() -> serde_json::Value {
    json!({"active": "holo", "profiles": {
        "current": {"name": "Current", "description": "Default live XREAL 1S settings", "brightness": 9, "dimmer": "theater",
            "color_temp": 4, "ultrawide": false, "stabilizer": true, "scale": "1.25", "rate": "max", "lock_screen": true,
            "omarchy_theme": "gruvbox"},
        "holo": {"name": "Holo", "description": "Clear lenses + xreal-holo AR theme + animated Cyber Horizon", "brightness": 9,
            "dimmer": "clear", "color_temp": 4, "screen_size_pct": 110, "screen_distance_m": 3.5, "ultrawide": false,
            "stabilizer": true, "scale": "1.25", "rate": "max", "lock_screen": true, "parallax_enabled": true,
            "parallax_style": "cyber_grid", "omarchy_theme": "xreal-holo"}
    }})
}
