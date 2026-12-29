//! XREAL X1-chip series driver (XREAL 1S, XREAL One, XREAL One Pro)
//! over USB Ethernet (`cdc_ncm` / `cdc_ether`) TCP ports `52998` (IMU) and `52999` (control).

use crate::discovery::discover_links;
use crate::drivers::{
    DetectedGlasses, DeviceCapabilities, GlassesBrand, GlassesTransport, SupportedModel,
};

pub const VID_XREAL: u16 = 0x3318;
// Verified against XREAL's live OTA device registry (`xreal.com/ota`):
// - One Pro:  0435 (uboot), 0436 (kernel)
// - One:      0437 (uboot), 0438 (kernel)
// - Neo:      043b (uboot), 043c (kernel)  [hub/accessory, NOT XREAL One]
// - 1S:       043d (uboot), 043e (kernel)
// - 1 Pro+:   0443 (uboot), 0444 (kernel)
pub const PID_ONE_PRO_UBOOT: u16 = 0x0435;
pub const PID_ONE_PRO: u16 = 0x0436;
pub const PID_ONE_UBOOT: u16 = 0x0437;
pub const PID_ONE: u16 = 0x0438;
pub const PID_1S_UBOOT: u16 = 0x043d;
pub const PID_1S: u16 = 0x043e;
pub const PID_ONE_PRO_PLUS_UBOOT: u16 = 0x0443;
pub const PID_ONE_PRO_PLUS: u16 = 0x0444;

pub fn x1_capabilities() -> DeviceCapabilities {
    DeviceCapabilities {
        dof: 3,
        has_imu: true,
        has_mag: true,
        has_brightness: true,
        brightness_levels: Some(10),
        has_dimmer: true,
        dimmer_levels: Some(3),
        has_color_temp: true,
        has_ultrawide: true,
        has_stabilizer: true,
        has_mode_3d: true,
        has_screen_size: true,
        has_screen_distance: true,
        has_auto_shutdown: true,
        has_proximity_sleep: true,
        has_proximity_sensor: false, // 0x273c latches on 1.9.1; Holos uses IMU motion worn detection
        has_recenter: true,
        has_hand_tracking: false,
    }
}

pub fn catalog() -> Vec<SupportedModel> {
    let caps = x1_capabilities();
    vec![
        SupportedModel {
            brand: GlassesBrand::Xreal,
            model: "XREAL 1S",
            vendor_id: VID_XREAL,
            product_id: PID_1S,
            transport: GlassesTransport::TcpX1,
            imu_hz: 1000,
            audio_match: "XREAL",
            display_match: "XREAL|Nreal",
            capabilities: caps.clone(),
        },
        SupportedModel {
            brand: GlassesBrand::Xreal,
            model: "XREAL One",
            vendor_id: VID_XREAL,
            product_id: PID_ONE,
            transport: GlassesTransport::TcpX1,
            imu_hz: 1000,
            audio_match: "XREAL",
            display_match: "XREAL|Nreal",
            capabilities: caps.clone(),
        },
        SupportedModel {
            brand: GlassesBrand::Xreal,
            model: "XREAL One Pro",
            vendor_id: VID_XREAL,
            product_id: PID_ONE_PRO,
            transport: GlassesTransport::TcpX1,
            imu_hz: 1000,
            audio_match: "XREAL",
            display_match: "XREAL|Nreal",
            capabilities: caps.clone(),
        },
        SupportedModel {
            brand: GlassesBrand::Xreal,
            model: "XREAL 1 Pro+",
            vendor_id: VID_XREAL,
            product_id: PID_ONE_PRO_PLUS,
            transport: GlassesTransport::TcpX1,
            imu_hz: 1000,
            audio_match: "XREAL",
            display_match: "XREAL|Nreal",
            capabilities: caps,
        },
    ]
}

pub fn discover(imu_port: u16) -> Vec<DetectedGlasses> {
    discover_links(imu_port)
        .into_iter()
        .map(|link| DetectedGlasses {
            brand: GlassesBrand::Xreal,
            model: link.product,
            vendor_id: link.vendor_id,
            product_id: link.product_id,
            transport: GlassesTransport::TcpX1,
            interface: link.interface,
            driver_name: link.driver,
            peer: format!("{}:{}", link.peer_ip, link.port),
            audio_match: "XREAL".into(),
            display_match: "XREAL|Nreal".into(),
            capabilities: x1_capabilities(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x1_pid_table_matches_official_xreal_registry() {
        let cat = catalog();
        assert!(cat.iter().any(|m| m.model == "XREAL 1S" && m.product_id == 0x043e));
        assert!(cat.iter().any(|m| m.model == "XREAL One" && m.product_id == 0x0438));
        assert!(cat.iter().any(|m| m.model == "XREAL One Pro" && m.product_id == 0x0436));
        assert!(cat.iter().any(|m| m.model == "XREAL 1 Pro+" && m.product_id == 0x0444));
        // 043c is XREAL Neo (accessory) and 043f/0440 are Helen — must not be listed as X1 glasses.
        assert!(!cat.iter().any(|m| matches!(m.product_id, 0x043c | 0x043f | 0x0440)));
        assert_eq!(PID_1S_UBOOT, 0x043d);
    }
}
