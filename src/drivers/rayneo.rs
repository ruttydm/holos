//! RayNeo / TCL AR glasses USB HID driver (Air 1s, Air 2/2s, Air 3/3s/3s Pro, Air 4, GT).
//!
//! VIDs/PIDs follow `XRLinuxDriver/src/devices/rayneo.c`:
//! - VID `0x1bbb`, PID `0xaf50` (Air 1s / Air 2 / Air 2s / Air 3 / Air 3s / Air 4)
//! - VID `0x3941`, PID `0xaf50` (RayNeo GT / GT Max)

use crate::control::{GlassesCommand, GlassesState};
use crate::drivers::{
    DeviceCapabilities, GlassesBrand, GlassesTransport, ImuSample, SupportedModel,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

pub const VID_RAYNEO: u16 = 0x1bbb;
pub const VID_RAYNEO_GT: u16 = 0x3941;
pub const PID_RAYNEO_AIR: u16 = 0xaf50;

pub const MAGIC_CMD: u8 = 0x66;
pub const MAGIC_IMU: u8 = 0x99;

fn rayneo_caps() -> DeviceCapabilities {
    DeviceCapabilities {
        dof: 3,
        has_imu: true,
        has_mag: false,
        has_brightness: false,
        brightness_levels: None,
        has_dimmer: false,
        dimmer_levels: None,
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
    vec![
        SupportedModel {
            brand: GlassesBrand::RayNeo,
            model: "RayNeo Air (2 / 2s / 3 / 3s / 4)",
            vendor_id: VID_RAYNEO,
            product_id: PID_RAYNEO_AIR,
            transport: GlassesTransport::UsbHid,
            imu_hz: 500,
            audio_match: "RayNeo",
            display_match: "RayNeo|TCL",
            capabilities: rayneo_caps(),
        },
        SupportedModel {
            brand: GlassesBrand::RayNeo,
            model: "RayNeo GT / GT MAX",
            vendor_id: VID_RAYNEO_GT,
            product_id: PID_RAYNEO_AIR,
            transport: GlassesTransport::UsbHid,
            imu_hz: 500,
            audio_match: "RayNeo",
            display_match: "RayNeo|TCL",
            capabilities: rayneo_caps(),
        },
    ]
}

/// Build a 64-byte RayNeo MCU control command (`0x66` magic).
pub fn build_mcu_command(cmd_type: u8, arg: u8) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = MAGIC_CMD;
    pkt[1] = cmd_type;
    pkt[2] = arg;
    pkt
}

/// Parse a 64-byte RayNeo HID IMU packet (`0x99` magic, little-endian f32 gyro + accel).
pub fn parse_imu_packet(buf: &[u8], fallback_ts_ns: u64) -> Option<ImuSample> {
    if buf.len() < 40 || buf[0] != MAGIC_IMU {
        return None;
    }
    let ts_us = u32::from_le_bytes(buf[4..8].try_into().ok()?) as u64;
    let timestamp_ns = if ts_us > 0 {
        ts_us.saturating_mul(1000)
    } else {
        fallback_ts_ns
    };
    let gx = f32::from_le_bytes(buf[8..12].try_into().ok()?);
    let gy = f32::from_le_bytes(buf[12..16].try_into().ok()?);
    let gz = f32::from_le_bytes(buf[16..20].try_into().ok()?);
    let ax = f32::from_le_bytes(buf[20..24].try_into().ok()?);
    let ay = f32::from_le_bytes(buf[24..28].try_into().ok()?);
    let az = f32::from_le_bytes(buf[28..32].try_into().ok()?);
    if !gx.is_finite() || !ay.is_finite() {
        return None;
    }
    Some(ImuSample {
        timestamp_ns,
        gyro_rad_s: [gx, gy, gz],
        accel_m_s2: [ax, ay, az],
        mag_ut: None,
        temperature_c: 0.0,
        device_id: None,
        proximity_worn: None,
    })
}

#[cfg(feature = "hid-drivers")]
pub fn query_state(vid: u16, pid: u16, model: &str) -> Option<GlassesState> {
    let api = hidapi::HidApi::new().ok()?;
    let _dev = api.open(vid, pid).ok()?;
    Some(GlassesState {
        connected: true,
        product_name: Some(model.to_string()),
        ..Default::default()
    })
}

#[cfg(not(feature = "hid-drivers"))]
pub fn query_state(_vid: u16, _pid: u16, _model: &str) -> Option<GlassesState> {
    None
}

#[cfg(feature = "hid-drivers")]
pub fn execute_command(vid: u16, pid: u16, cmd: GlassesCommand) -> Result<(), String> {
    let api = hidapi::HidApi::new().map_err(|e| format!("hidapi init failed: {e}"))?;
    let dev = api
        .open(vid, pid)
        .map_err(|e| format!("open RayNeo HID {vid:04x}:{pid:04x} failed: {e}"))?;
    match cmd {
        GlassesCommand::Mode3d(on) => {
            let pkt = build_mcu_command(0x06, u8::from(on));
            dev.write(&pkt)
                .map_err(|e| format!("RayNeo HID write error: {e}"))?;
            Ok(())
        }
        _ => Err("Setting is not supported on RayNeo HID glasses".into()),
    }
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
    let api = hidapi::HidApi::new().map_err(|e| format!("hidapi init failed: {e}"))?;
    let dev = api
        .open(vid, pid)
        .map_err(|e| format!("open RayNeo HID {vid:04x}:{pid:04x} failed: {e}"))?;

    // Open IMU stream
    let start = build_mcu_command(0x01, 0x01);
    let _ = dev.write(&start);

    let origin = std::time::Instant::now();
    let mut buf = [0u8; 64];
    while !stop.load(Ordering::Relaxed) {
        match dev.read_timeout(&mut buf, 250) {
            Ok(n) if n >= 40 => {
                let fallback_ns = origin.elapsed().as_nanos() as u64;
                if let Some(sample) = parse_imu_packet(&buf[..n], fallback_ns) {
                    if tx.blocking_send(sample).is_err() {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => return Err(format!("RayNeo HID read error: {e}")),
        }
    }
    let stop_pkt = build_mcu_command(0x01, 0x00);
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
    fn parses_rayneo_imu_packet() {
        let mut pkt = [0u8; 64];
        pkt[0] = MAGIC_IMU;
        pkt[4..8].copy_from_slice(&12_345u32.to_le_bytes());
        pkt[8..12].copy_from_slice(&0.12f32.to_le_bytes());
        pkt[24..28].copy_from_slice(&9.80f32.to_le_bytes());
        let sample = parse_imu_packet(&pkt, 0).expect("valid rayneo packet");
        assert_eq!(sample.timestamp_ns, 12_345_000);
        assert!((sample.gyro_rad_s[0] - 0.12).abs() < 1e-5);
        assert!((sample.accel_m_s2[1] - 9.80).abs() < 1e-5);
    }
}
