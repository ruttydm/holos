//! XREAL X1-chip series driver (XREAL 1S, XREAL One, XREAL One Pro)
//! over USB Ethernet (`cdc_ncm` / `cdc_ether`) TCP ports `52998` (IMU) and `52999` (control).

use crate::discovery::discover_links;
use crate::drivers::{
    DetectedGlasses, DeviceCapabilities, GlassesBrand, GlassesTransport, SupportedModel,
};

pub const VID_XREAL: u16 = 0x3318;
pub const PID_ONE: u16 = 0x043c;
pub const PID_1S: u16 = 0x043e;
pub const PID_ONE_PRO: u16 = 0x043f;
pub const PID_ONE_PRO_L: u16 = 0x0440;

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
            model: "XREAL One Pro (L)",
            vendor_id: VID_XREAL,
            product_id: PID_ONE_PRO_L,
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
