//! VITURE AR glasses USB HID driver (VITURE One, One Lite, Pro, Pro 2, Luma, Beast).
//!
//! Classic MCU/IMU HID framing (VID `0x35ca`):
//! - MCU commands: `0xFF 0xFE` header, CRC16-CCITT, length, command ID (`0x0015` IMU on/off,
//!   `0x0041` get 3D, `0x0042` set 3D, `0x0013` electrochromic film).
//! - IMU reports: `0xFF 0xFC` header, CRC16, big-endian float Euler angles / quaternion & timestamp.

use crate::control::{DimmerMode, GlassesCommand, GlassesState};
use crate::drivers::{
    DeviceCapabilities, GlassesBrand, GlassesTransport, ImuSample, SupportedModel,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

pub const VID_VITURE: u16 = 0x35ca;

pub const MCU_CMD_EC_FILM: u16 = 0x0013;
pub const MCU_CMD_IMU_STATE: u16 = 0x0015;
pub const MCU_CMD_GET_3D: u16 = 0x0041;
pub const MCU_CMD_SET_3D: u16 = 0x0042;

fn viture_caps(has_dimmer: bool) -> DeviceCapabilities {
    DeviceCapabilities {
        dof: 3,
        has_imu: true,
        has_mag: false,
        has_brightness: false,
        brightness_levels: None,
        has_dimmer,
        dimmer_levels: if has_dimmer { Some(2) } else { None },
        has_color_temp: false,
        has_ultrawide: false,
        has_stabilizer: false,
        has_mode_3d: true,
        has_screen_size: false,
        has_screen_distance: false,
        has_auto_shutdown: false,
        has_proximity_sleep: false,
        has_proximity_sensor: false,
        has_recenter: false,
        has_hand_tracking: false,
    }
}

pub fn catalog() -> Vec<SupportedModel> {
    const MODELS: &[(u16, &str, bool)] = &[
        (0x1011, "VITURE One", true),
        (0x1013, "VITURE One", true),
        (0x1017, "VITURE One", true),
        (0x1015, "VITURE One Lite", false),
        (0x101b, "VITURE One Lite", false),
        (0x1019, "VITURE Pro", true),
        (0x101d, "VITURE Pro XR", true),
        (0x1301, "VITURE Pro 2", true),
        (0x1131, "VITURE Luma", true),
        (0x1121, "VITURE Luma Pro", true),
        (0x1141, "VITURE Luma Pro", true),
        (0x1151, "VITURE Luma Cyber", true),
        (0x1101, "VITURE Luma Ultra", true),
        (0x1104, "VITURE Luma Ultra", true),
        (0x1201, "VITURE Beast", true),
        (0x1211, "VITURE Beast", true),
        (0x1221, "VITURE Phantom Beast", true),
    ];

    MODELS
        .iter()
        .map(|&(pid, model, dimmer)| SupportedModel {
            brand: GlassesBrand::Viture,
            model,
            vendor_id: VID_VITURE,
            product_id: pid,
            transport: GlassesTransport::UsbHid,
            imu_hz: 240,
            audio_match: "VITURE",
            display_match: "VITURE",
            capabilities: viture_caps(dimmer),
        })
        .collect()
}

/// CRC16-CCITT (poly 0x1021, init 0xFFFF) used by VITURE HID MCU frames.
pub fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Build a VITURE MCU control frame (`0xFF 0xFE`).
pub fn build_mcu_packet(msg_id: u16, payload: &[u8]) -> Vec<u8> {
    let total_len = (16 + payload.len()) as u16;
    let mut pkt = vec![0u8; 2 + 2 + 2 + 10 + payload.len() + 1];
    pkt[0] = 0xFF;
    pkt[1] = 0xFE;
    // CRC placeholder at [2..4]
    pkt[4..6].copy_from_slice(&total_len.to_le_bytes());
    // [6..14] = reserved/msg_counter
    pkt[14..16].copy_from_slice(&msg_id.to_le_bytes());
    pkt[16..16 + payload.len()].copy_from_slice(payload);
    let end = pkt.len() - 1;
    pkt[end] = 0x03; // ETX
    let crc = crc16_ccitt(&pkt[4..end]);
    pkt[2..4].copy_from_slice(&crc.to_le_bytes());
    pkt
}

/// Parse a VITURE `0xFF 0xFC` IMU HID packet.
///
/// VITURE classic firmware streams big-endian f32 Euler `(roll, pitch, yaw)` in degrees at
/// payload offsets `[18..30]` (and optional quaternion `[36..52]`). We convert angular deltas
/// into a synthetic gyro rate and gravity-projected accel vector so Holos's unified fusion
/// and worn detector work identically across brands.
pub fn parse_imu_packet(
    buf: &[u8],
    prev_euler_deg: &mut Option<([f32; 3], u64)>,
    now_ns: u64,
) -> Option<ImuSample> {
    if buf.len() < 30 || buf[0] != 0xFF || buf[1] != 0xFC {
        return None;
    }
    let roll_deg = f32::from_be_bytes(buf[18..22].try_into().ok()?);
    let pitch_deg = f32::from_be_bytes(buf[22..26].try_into().ok()?);
    let yaw_deg = f32::from_be_bytes(buf[26..30].try_into().ok()?);
    if !roll_deg.is_finite() || !pitch_deg.is_finite() || !yaw_deg.is_finite() {
        return None;
    }

    let euler = [roll_deg, pitch_deg, yaw_deg];
    let gyro_rad_s = if let Some((prev, prev_ts)) = *prev_euler_deg {
        let dt = ((now_ns.saturating_sub(prev_ts)) as f32 * 1e-9).clamp(0.001, 0.1);
        let d_roll = wrap_deg(euler[0] - prev[0]).to_radians() / dt;
        let d_pitch = wrap_deg(euler[1] - prev[1]).to_radians() / dt;
        let d_yaw = wrap_deg(euler[2] - prev[2]).to_radians() / dt;
        [d_pitch, d_yaw, -d_roll]
    } else {
        [0.0, 0.0, 0.0]
    };
    *prev_euler_deg = Some((euler, now_ns));

    let p = pitch_deg.to_radians();
    let r = roll_deg.to_radians();
    let g = 9.80665f32;
    let accel_m_s2 = [
        -g * r.sin() * p.cos(),
        g * r.cos() * p.cos(),
        -g * p.sin(),
    ];

    Some(ImuSample {
        timestamp_ns: now_ns,
        gyro_rad_s,
        accel_m_s2,
        mag_ut: None,
        temperature_c: 0.0,
        device_id: None,
        proximity_worn: None,
    })
}

fn wrap_deg(mut d: f32) -> f32 {
    while d > 180.0 {
        d -= 360.0;
    }
    while d < -180.0 {
        d += 360.0;
    }
    d
}

#[cfg(feature = "hid-drivers")]
fn open_viture(vid: u16, pid: u16) -> Result<hidapi::HidDevice, String> {
    let api = hidapi::HidApi::new().map_err(|e| format!("hidapi init failed: {e}"))?;
    api.open(vid, pid)
        .map_err(|e| format!("open VITURE HID {vid:04x}:{pid:04x} failed: {e}"))
}

#[cfg(feature = "hid-drivers")]
pub fn query_state(vid: u16, pid: u16, model: &str) -> Option<GlassesState> {
    let dev = open_viture(vid, pid).ok()?;
    let mut st = GlassesState {
        connected: true,
        product_name: Some(model.to_string()),
        dimmer_levels: Some(2),
        ..Default::default()
    };
    let req = build_mcu_packet(MCU_CMD_GET_3D, &[]);
    if dev.write(&req).is_ok() {
        let mut buf = [0u8; 64];
        if let Ok(n) = dev.read_timeout(&mut buf, 200) {
            if n >= 18 && buf[0] == 0xFF && buf[1] == 0xFE {
                st.mode_3d = Some(buf[17] != 0);
            }
        }
    }
    Some(st)
}

#[cfg(not(feature = "hid-drivers"))]
pub fn query_state(_vid: u16, _pid: u16, _model: &str) -> Option<GlassesState> {
    None
}

#[cfg(feature = "hid-drivers")]
pub fn execute_command(vid: u16, pid: u16, cmd: GlassesCommand) -> Result<(), String> {
    let dev = open_viture(vid, pid)?;
    let pkt = match cmd {
        GlassesCommand::Mode3d(on) => build_mcu_packet(MCU_CMD_SET_3D, &[u8::from(on)]),
        GlassesCommand::Dimmer(mode) => {
            let dark = !matches!(mode, DimmerMode::Clear);
            build_mcu_packet(MCU_CMD_EC_FILM, &[u8::from(dark)])
        }
        _ => return Err("Setting is not supported on VITURE HID glasses".into()),
    };
    dev.write(&pkt)
        .map_err(|e| format!("VITURE HID write error: {e}"))?;
    Ok(())
}

#[cfg(not(feature = "hid-drivers"))]
pub fn execute_command(_vid: u16, _pid: u16, _cmd: GlassesCommand) -> Result<(), String> {
    Err("HID drivers feature is disabled".into())
}

#[cfg(feature = "hid-drivers")]
pub fn stream_imu(
    vid: u16,
    pid: u16,
    tx: mpsc::Sender<ImuSample>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let dev = open_viture(vid, pid)?;
    let start = build_mcu_packet(MCU_CMD_IMU_STATE, &[0x01]);
    let _ = dev.write(&start);

    let origin = std::time::Instant::now();
    let mut prev = None;
    let mut buf = [0u8; 64];
    while !stop.load(Ordering::Relaxed) {
        match dev.read_timeout(&mut buf, 250) {
            Ok(n) if n >= 30 => {
                let now_ns = origin.elapsed().as_nanos() as u64;
                if let Some(sample) = parse_imu_packet(&buf[..n], &mut prev, now_ns) {
                    if tx.blocking_send(sample).is_err() {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => return Err(format!("VITURE HID read error: {e}")),
        }
    }
    let stop_pkt = build_mcu_packet(MCU_CMD_IMU_STATE, &[0x00]);
    let _ = dev.write(&stop_pkt);
    Ok(())
}

#[cfg(not(feature = "hid-drivers"))]
pub fn stream_imu(
    _vid: u16,
    _pid: u16,
    _tx: mpsc::Sender<ImuSample>,
    _stop: Arc<AtomicBool>,
) -> Result<(), String> {
    Err("HID drivers feature is disabled".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_viture_imu_euler_packet() {
        let mut pkt = [0u8; 64];
        pkt[0] = 0xFF;
        pkt[1] = 0xFC;
        pkt[18..22].copy_from_slice(&0.0f32.to_be_bytes());
        pkt[22..26].copy_from_slice(&10.0f32.to_be_bytes());
        pkt[26..30].copy_from_slice(&20.0f32.to_be_bytes());

        let mut prev = None;
        let s1 = parse_imu_packet(&pkt, &mut prev, 10_000_000).expect("first sample");
        assert_eq!(s1.gyro_rad_s, [0.0, 0.0, 0.0]);

        pkt[26..30].copy_from_slice(&21.0f32.to_be_bytes());
        let s2 = parse_imu_packet(&pkt, &mut prev, 20_000_000).expect("second sample");
        assert!(s2.gyro_rad_s[1] > 1.0); // +1 deg over 10 ms = 100 deg/s ~ 1.745 rad/s
    }

    #[test]
    fn builds_viture_mcu_frame_with_crc() {
        let pkt = build_mcu_packet(MCU_CMD_SET_3D, &[1]);
        assert_eq!(&pkt[0..2], &[0xFF, 0xFE]);
        assert_eq!(*pkt.last().unwrap(), 0x03);
        let crc = crc16_ccitt(&pkt[4..pkt.len() - 1]);
        assert_eq!(u16::from_le_bytes([pkt[2], pkt[3]]), crc);
    }
}
