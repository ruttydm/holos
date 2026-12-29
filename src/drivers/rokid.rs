//! Rokid Air / Max / Max 2 USB HID driver.
//!
//! Packet layouts follow `ar-drivers-rs/src/rokid.rs`:
//! - Report ID `4`: split sensor packets (`sensor_type` 1 = accel, 2 = gyro, 3 = mag).
//! - Report ID `17`: combined 64-byte accel + gyro + mag + keys + proximity packet.
//! - Report ID `2`: misc packet with keys & proximity sensor state.

use crate::control::{GlassesCommand, GlassesState};
use crate::drivers::{
    DeviceCapabilities, GlassesBrand, GlassesTransport, ImuSample, SupportedModel,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

pub const VID_ROKID: u16 = 0x04d2;
pub const PID_ROKID_AIR: u16 = 0x162f;
pub const PID_ROKID_MAX: u16 = 0x162d;
pub const PID_ROKID_MAX_2: u16 = 0x2002;

fn rokid_caps() -> DeviceCapabilities {
    DeviceCapabilities {
        dof: 3,
        has_imu: true,
        has_mag: true,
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
        has_proximity_sensor: true,
        has_recenter: false,
        has_hand_tracking: false,
    }
}

pub fn catalog() -> Vec<SupportedModel> {
    vec![
        SupportedModel {
            brand: GlassesBrand::Rokid,
            model: "Rokid Air",
            vendor_id: VID_ROKID,
            product_id: PID_ROKID_AIR,
            transport: GlassesTransport::UsbHid,
            imu_hz: 1000,
            audio_match: "Rokid",
            display_match: "Rokid",
            capabilities: rokid_caps(),
        },
        SupportedModel {
            brand: GlassesBrand::Rokid,
            model: "Rokid Max",
            vendor_id: VID_ROKID,
            product_id: PID_ROKID_MAX,
            transport: GlassesTransport::UsbHid,
            imu_hz: 1000,
            audio_match: "Rokid",
            display_match: "Rokid",
            capabilities: rokid_caps(),
        },
        SupportedModel {
            brand: GlassesBrand::Rokid,
            model: "Rokid Max 2",
            vendor_id: VID_ROKID,
            product_id: PID_ROKID_MAX_2,
            transport: GlassesTransport::UsbHid,
            imu_hz: 1000,
            audio_match: "Rokid",
            display_match: "Rokid",
            capabilities: rokid_caps(),
        },
    ]
}

#[derive(Default)]
pub struct RokidPacketAssembler {
    last_accel: Option<([f32; 3], u64)>,
    last_gyro: Option<([f32; 3], u64)>,
    last_mag: Option<[f32; 3]>,
}

impl RokidPacketAssembler {
    pub fn push(&mut self, buf: &[u8]) -> Option<ImuSample> {
        if buf.len() < 48 {
            return None;
        }
        match buf[0] {
            // Report ID 4: split sensor report
            4 => {
                let sensor_type = buf[1];
                let ts_us = u64::from_le_bytes(buf[8..16].try_into().ok()?);
                let v = [
                    f32::from_le_bytes(buf[16..20].try_into().ok()?),
                    f32::from_le_bytes(buf[20..24].try_into().ok()?),
                    f32::from_le_bytes(buf[24..28].try_into().ok()?),
                ];
                match sensor_type {
                    1 => self.last_accel = Some((v, ts_us)),
                    2 => self.last_gyro = Some((v, ts_us)),
                    3 => self.last_mag = Some(v),
                    _ => return None,
                }
                if let (Some((accel, a_ts)), Some((gyro, g_ts))) = (self.last_accel, self.last_gyro)
                {
                    if a_ts == g_ts {
                        self.last_accel = None;
                        self.last_gyro = None;
                        return Some(ImuSample {
                            timestamp_ns: a_ts.saturating_mul(1000),
                            gyro_rad_s: gyro,
                            accel_m_s2: accel,
                            mag_ut: self.last_mag,
                            temperature_c: 0.0,
                            device_id: None,
                            proximity_worn: None,
                        });
                    }
                }
                None
            }
            // Report ID 17: combined accel + gyro + mag + proximity
            17 if buf.len() >= 56 => {
                let ts_ns = u64::from_le_bytes(buf[1..9].try_into().ok()?);
                let accel = [
                    f32::from_le_bytes(buf[9..13].try_into().ok()?),
                    f32::from_le_bytes(buf[13..17].try_into().ok()?),
                    f32::from_le_bytes(buf[17..21].try_into().ok()?),
                ];
                let gyro = [
                    f32::from_le_bytes(buf[21..25].try_into().ok()?),
                    f32::from_le_bytes(buf[25..29].try_into().ok()?),
                    f32::from_le_bytes(buf[29..33].try_into().ok()?),
                ];
                let mag = [
                    f32::from_le_bytes(buf[33..37].try_into().ok()?),
                    f32::from_le_bytes(buf[37..41].try_into().ok()?),
                    f32::from_le_bytes(buf[41..45].try_into().ok()?),
                ];
                let proxy = buf[52];
                let proximity_worn = match proxy {
                    1 => Some(true),
                    2 => Some(false),
                    _ => None,
                };
                Some(ImuSample {
                    timestamp_ns: ts_ns,
                    gyro_rad_s: gyro,
                    accel_m_s2: accel,
                    mag_ut: Some(mag),
                    temperature_c: 0.0,
                    device_id: None,
                    proximity_worn,
                })
            }
            _ => None,
        }
    }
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

pub fn execute_command(_vid: u16, _pid: u16, cmd: GlassesCommand) -> Result<(), String> {
    match cmd {
        GlassesCommand::Mode3d(_) => Err(
            "Rokid 2D/3D switching uses USB vendor control transfers; hold the Rokid brightness button 2s or configure libusb permissions"
                .into(),
        ),
        _ => Err("Setting is not supported on Rokid HID glasses".into()),
    }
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
        .map_err(|e| format!("open Rokid HID {vid:04x}:{pid:04x} failed: {e}"))?;

    let mut asm = RokidPacketAssembler::default();
    let mut buf = [0u8; 64];
    while !stop.load(Ordering::Relaxed) {
        match dev.read_timeout(&mut buf, 250) {
            Ok(n) if n >= 48 => {
                if let Some(sample) = asm.push(&buf[..n]) {
                    if tx.blocking_send(sample).is_err() {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => return Err(format!("Rokid HID read error: {e}")),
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
    fn parses_rokid_combined_report_17() {
        let mut pkt = [0u8; 64];
        pkt[0] = 17;
        pkt[1..9].copy_from_slice(&5_000_000u64.to_le_bytes());
        pkt[13..17].copy_from_slice(&9.81f32.to_le_bytes());
        pkt[25..29].copy_from_slice(&0.25f32.to_le_bytes());
        pkt[52] = 1; // worn

        let mut asm = RokidPacketAssembler::default();
        let sample = asm.push(&pkt).expect("combined sample");
        assert_eq!(sample.timestamp_ns, 5_000_000);
        assert!((sample.accel_m_s2[1] - 9.81).abs() < 1e-4);
        assert!((sample.gyro_rad_s[1] - 0.25).abs() < 1e-4);
        assert_eq!(sample.proximity_worn, Some(true));
    }
}
