//! XREAL Air / Air 2 / Air 2 Pro / Air 2 Ultra USB HID driver.
//!
//! Wire format follows the open-source `ar-drivers-rs` / `nrealAirLinuxDriver` specs:
//! - MCU control packets on interface 4 (interface 0 on Air 2 Ultra): `0xfd` header + CRC32 + cmd_id.
//! - IMU sensor packets on interface 3 (interface 2 on Air 2 Ultra): `0x01 0x02` magic,
//!   64-bit timestamp, and 24-bit signed gyro/accel vectors scaled by embedded ratios.

use crate::control::{DimmerMode, GlassesCommand, GlassesState};
use crate::drivers::{
    DeviceCapabilities, GlassesBrand, GlassesTransport, ImuSample, SupportedModel,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

pub const VID_XREAL: u16 = 0x3318;
pub const PID_AIR: u16 = 0x0424;
pub const PID_AIR_2: u16 = 0x0428;
pub const PID_AIR_2_PRO: u16 = 0x0432;
pub const PID_AIR_2_ULTRA: u16 = 0x0426;

pub const MCU_CMD_GET_BRIGHTNESS: u16 = 0x03;
pub const MCU_CMD_SET_BRIGHTNESS: u16 = 0x04;
pub const MCU_CMD_GET_DISP_MODE: u16 = 0x07;
pub const MCU_CMD_SET_DISP_MODE: u16 = 0x08;
pub const MCU_CMD_GET_SERIAL: u16 = 0x15;
pub const MCU_CMD_SET_DIMMER: u16 = 0x17;
pub const IMU_CMD_START_STREAM: u8 = 0x19;

fn base_caps(has_dimmer: bool, dof: u8) -> DeviceCapabilities {
    DeviceCapabilities {
        dof,
        has_imu: true,
        has_mag: true,
        has_brightness: true,
        brightness_levels: Some(8),
        has_dimmer,
        dimmer_levels: if has_dimmer { Some(3) } else { None },
        has_color_temp: false,
        has_ultrawide: false,
        has_stabilizer: false,
        has_mode_3d: true,
        has_screen_size: false,
        has_screen_distance: false,
        has_auto_shutdown: false,
        has_proximity_sleep: false,
        has_proximity_sensor: true,
        has_recenter: false,
        has_hand_tracking: false,
    }
}

pub fn catalog() -> Vec<SupportedModel> {
    vec![
        SupportedModel {
            brand: GlassesBrand::Xreal,
            model: "XREAL Air",
            vendor_id: VID_XREAL,
            product_id: PID_AIR,
            transport: GlassesTransport::UsbHid,
            imu_hz: 1000,
            audio_match: "Air",
            display_match: "Nreal|XREAL",
            capabilities: base_caps(false, 3),
        },
        SupportedModel {
            brand: GlassesBrand::Xreal,
            model: "XREAL Air 2",
            vendor_id: VID_XREAL,
            product_id: PID_AIR_2,
            transport: GlassesTransport::UsbHid,
            imu_hz: 1000,
            audio_match: "Air 2",
            display_match: "Nreal|XREAL",
            capabilities: base_caps(false, 3),
        },
        SupportedModel {
            brand: GlassesBrand::Xreal,
            model: "XREAL Air 2 Pro",
            vendor_id: VID_XREAL,
            product_id: PID_AIR_2_PRO,
            transport: GlassesTransport::UsbHid,
            imu_hz: 1000,
            audio_match: "Air 2",
            display_match: "Nreal|XREAL",
            capabilities: base_caps(true, 3),
        },
        SupportedModel {
            brand: GlassesBrand::Xreal,
            model: "XREAL Air 2 Ultra",
            vendor_id: VID_XREAL,
            product_id: PID_AIR_2_ULTRA,
            transport: GlassesTransport::UsbHid,
            imu_hz: 1000,
            audio_match: "Air 2",
            display_match: "Nreal|XREAL",
            capabilities: base_caps(true, 6),
        },
    ]
}

pub fn mcu_interface_for(pid: u16) -> i32 {
    if pid == PID_AIR_2_ULTRA { 0 } else { 4 }
}

pub fn imu_interface_for(pid: u16) -> i32 {
    if pid == PID_AIR_2_ULTRA { 2 } else { 3 }
}

/// Standard CRC32 (IEEE 802.3) used in XREAL Air MCU & IMU HID packets.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Serialize a 64-byte XREAL Air MCU control packet.
pub fn build_mcu_packet(cmd_id: u16, payload: &[u8]) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    let len = (17 + payload.len()) as u16;
    pkt[0] = 0xfd;
    pkt[5..7].copy_from_slice(&len.to_le_bytes());
    // bytes 7..15 = timestamp (0)
    pkt[15..17].copy_from_slice(&cmd_id.to_le_bytes());
    // bytes 17..22 = reserved
    let copy_len = payload.len().min(64 - 22);
    pkt[22..22 + copy_len].copy_from_slice(&payload[..copy_len]);
    let crc = crc32_ieee(&pkt[5..22 + copy_len]);
    pkt[1..5].copy_from_slice(&crc.to_le_bytes());
    pkt
}

/// Serialize a 64-byte XREAL Air IMU control command (e.g. `0x19` enable stream).
pub fn build_imu_command(cmd_id: u8, payload: &[u8]) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0xaa;
    let body_len = (2 + payload.len()) as u16;
    pkt[5..7].copy_from_slice(&body_len.to_le_bytes());
    pkt[7] = cmd_id;
    let copy_len = payload.len().min(64 - 8);
    pkt[8..8 + copy_len].copy_from_slice(&payload[..copy_len]);
    let crc = crc32_ieee(&pkt[5..8 + copy_len]);
    pkt[1..5].copy_from_slice(&crc.to_le_bytes());
    pkt
}

fn read_i24_le(bytes: &[u8]) -> i32 {
    let raw = (bytes[0] as u32) | ((bytes[1] as u32) << 8) | ((bytes[2] as u32) << 16);
    if raw & 0x0080_0000 != 0 {
        (raw | 0xFF00_0000) as i32
    } else {
        raw as i32
    }
}

/// Parse a 64-byte XREAL Air IMU HID report (`0x01 0x02` header) into a normalized Holos `ImuSample`.
pub fn parse_imu_packet(buf: &[u8]) -> Option<ImuSample> {
    if buf.len() < 56 || buf[0] != 0x01 || buf[1] != 0x02 {
        return None;
    }
    let timestamp_ns = u64::from_le_bytes(buf[4..12].try_into().ok()?);
    let gyro_mul = u16::from_le_bytes(buf[12..14].try_into().ok()?) as f32;
    let gyro_div = u32::from_le_bytes(buf[14..18].try_into().ok()?) as f32;
    let gx_raw = read_i24_le(&buf[18..21]) as f32;
    let gy_raw = read_i24_le(&buf[21..24]) as f32;
    let gz_raw = read_i24_le(&buf[24..27]) as f32;

    let accel_mul = u16::from_le_bytes(buf[27..29].try_into().ok()?) as f32;
    let accel_div = u32::from_le_bytes(buf[29..33].try_into().ok()?) as f32;
    let ax_raw = read_i24_le(&buf[33..36]) as f32;
    let ay_raw = read_i24_le(&buf[36..39]) as f32;
    let az_raw = read_i24_le(&buf[39..42]) as f32;

    if gyro_div <= 0.0 || accel_div <= 0.0 {
        return None;
    }

    let deg_to_rad = std::f32::consts::PI / 180.0;
    let gyro_scale = (gyro_mul / gyro_div) * deg_to_rad;
    let accel_scale = (accel_mul / accel_div) * 9.80665;

    // XREAL Air raw axes -> Holos head frame (+X Right, +Y Up, +Z Back)
    Some(ImuSample {
        timestamp_ns,
        gyro_rad_s: [gx_raw * gyro_scale, gy_raw * gyro_scale, gz_raw * gyro_scale],
        accel_m_s2: [ax_raw * accel_scale, ay_raw * accel_scale, az_raw * accel_scale],
        mag_ut: None,
        temperature_c: 0.0,
        device_id: None,
        proximity_worn: None,
    })
}

#[cfg(feature = "hid-drivers")]
fn open_interface(vid: u16, pid: u16, iface: i32) -> Result<hidapi::HidDevice, String> {
    let api = hidapi::HidApi::new().map_err(|e| format!("hidapi init failed: {e}"))?;
    let info = api
        .device_list()
        .find(|d| d.vendor_id() == vid && d.product_id() == pid && d.interface_number() == iface)
        .ok_or_else(|| format!("XREAL Air HID {vid:04x}:{pid:04x} interface {iface} not found"))?;
    info.open_device(&api)
        .map_err(|e| format!("open HID failed (check udev 70-holos-glasses.rules): {e}"))
}

#[cfg(feature = "hid-drivers")]
pub fn query_state(vid: u16, pid: u16, model: &str) -> Option<GlassesState> {
    let dev = open_interface(vid, pid, mcu_interface_for(pid)).ok()?;
    let mut st = GlassesState {
        connected: true,
        product_name: Some(model.to_string()),
        brightness_levels: Some(8),
        dimmer_levels: if pid == PID_AIR_2_PRO || pid == PID_AIR_2_ULTRA {
            Some(3)
        } else {
            None
        },
        ..Default::default()
    };

    if let Some(resp) = mcu_transact(&dev, MCU_CMD_GET_BRIGHTNESS, &[]) {
        if let Some(&b) = resp.get(1) {
            st.brightness = Some(b.min(7));
        }
    }
    if let Some(resp) = mcu_transact(&dev, MCU_CMD_GET_DISP_MODE, &[]) {
        if let Some(&m) = resp.get(1) {
            st.mode_3d = Some(matches!(m, 3 | 4 | 8 | 9));
        }
    }
    if let Some(resp) = mcu_transact(&dev, MCU_CMD_GET_SERIAL, &[]) {
        if resp.len() > 1 {
            let s: String = resp[1..]
                .iter()
                .take_while(|&&b| b != 0)
                .map(|&b| b as char)
                .collect();
            if !s.is_empty() {
                st.serial_id = Some(s);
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
fn mcu_transact(dev: &hidapi::HidDevice, cmd_id: u16, payload: &[u8]) -> Option<Vec<u8>> {
    let pkt = build_mcu_packet(cmd_id, payload);
    dev.write(&pkt).ok()?;
    let mut buf = [0u8; 64];
    for _ in 0..8 {
        let n = dev.read_timeout(&mut buf, 250).ok()?;
        if n >= 22 && buf[0] == 0xfd {
            let resp_cmd = u16::from_le_bytes([buf[15], buf[16]]);
            if resp_cmd == cmd_id {
                let len = u16::from_le_bytes([buf[5], buf[6]]) as usize;
                let data_len = len.saturating_sub(17).min(64 - 22);
                return Some(buf[22..22 + data_len].to_vec());
            }
        }
    }
    None
}

#[cfg(feature = "hid-drivers")]
pub fn execute_command(vid: u16, pid: u16, cmd: GlassesCommand) -> Result<(), String> {
    let dev = open_interface(vid, pid, mcu_interface_for(pid))?;
    match cmd {
        GlassesCommand::Brightness(v) => {
            mcu_transact(&dev, MCU_CMD_SET_BRIGHTNESS, &[v.min(7)])
                .ok_or("XREAL Air did not acknowledge brightness")?;
            Ok(())
        }
        GlassesCommand::Mode3d(on) => {
            let mode = if on { 3u8 } else { 1u8 };
            mcu_transact(&dev, MCU_CMD_SET_DISP_MODE, &[mode])
                .ok_or("XREAL Air did not acknowledge 2D/3D mode")?;
            Ok(())
        }
        GlassesCommand::Dimmer(mode) if pid == PID_AIR_2_PRO || pid == PID_AIR_2_ULTRA => {
            let level = match mode {
                DimmerMode::Clear => 0u8,
                DimmerMode::Shade => 1u8,
                DimmerMode::Theater => 2u8,
            };
            mcu_transact(&dev, MCU_CMD_SET_DIMMER, &[level])
                .ok_or("XREAL Air 2 Pro did not acknowledge dimmer level")?;
            Ok(())
        }
        _ => Err("Setting is not supported on XREAL Air series glasses".into()),
    }
}

#[cfg(not(feature = "hid-drivers"))]
pub fn execute_command(_vid: u16, _pid: u16, _cmd: GlassesCommand) -> Result<(), String> {
    Err("HID drivers feature is disabled in this build".into())
}

#[cfg(feature = "hid-drivers")]
pub fn stream_imu(
    vid: u16,
    pid: u16,
    tx: mpsc::Sender<ImuSample>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let dev = open_interface(vid, pid, imu_interface_for(pid))?;
    // Enable IMU data streaming (cmd 0x19 = 1)
    let start_cmd = build_imu_command(IMU_CMD_START_STREAM, &[0x01]);
    let _ = dev.write(&start_cmd);

    let mut buf = [0u8; 64];
    while !stop.load(Ordering::Relaxed) {
        match dev.read_timeout(&mut buf, 250) {
            Ok(n) if n >= 56 => {
                if let Some(sample) = parse_imu_packet(&buf[..n]) {
                    if tx.blocking_send(sample).is_err() {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => return Err(format!("XREAL Air HID read error: {e}")),
        }
    }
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
    fn parses_synthetic_xreal_air_imu_packet() {
        let mut pkt = [0u8; 64];
        pkt[0] = 0x01;
        pkt[1] = 0x02;
        pkt[4..12].copy_from_slice(&1_234_567_890u64.to_le_bytes());
        // gyro_mul = 1000, gyro_div = 100000 -> 0.01 deg/s per count
        pkt[12..14].copy_from_slice(&1000u16.to_le_bytes());
        pkt[14..18].copy_from_slice(&100_000u32.to_le_bytes());
        // gx = -1000 (24-bit two's complement)
        let gx = (-1000i32).to_le_bytes();
        pkt[18..21].copy_from_slice(&gx[..3]);
        // accel_mul = 1, accel_div = 1000 -> 1 mg per count, ay = +1000 -> +9.80665 m/s^2
        pkt[27..29].copy_from_slice(&1u16.to_le_bytes());
        pkt[29..33].copy_from_slice(&1000u32.to_le_bytes());
        let ay = 1000i32.to_le_bytes();
        pkt[36..39].copy_from_slice(&ay[..3]);

        let sample = parse_imu_packet(&pkt).expect("valid IMU packet");
        assert_eq!(sample.timestamp_ns, 1_234_567_890);
        assert!((sample.gyro_rad_s[0] - (-10.0f32.to_radians())).abs() < 1e-4);
        assert!((sample.accel_m_s2[1] - 9.80665).abs() < 1e-3);
    }

    #[test]
    fn builds_valid_crc_mcu_packet() {
        let pkt = build_mcu_packet(MCU_CMD_SET_BRIGHTNESS, &[5]);
        assert_eq!(pkt[0], 0xfd);
        let expected_crc = crc32_ieee(&pkt[5..23]);
        assert_eq!(u32::from_le_bytes(pkt[1..5].try_into().unwrap()), expected_crc);
        assert_eq!(pkt[22], 5);
    }
}
