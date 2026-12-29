//! Multi-brand AR/XR glasses driver architecture and discovery registry.
//!
//! Supported hardware families:
//! - **XREAL X1 series** (1S, One, One Pro) — USB Ethernet TCP 52998/52999 (`xreal_x1`)
//! - **XREAL Air series** (Air, Air 2, Air 2 Pro, Air 2 Ultra) — USB HID (`xreal_air`)
//! - **VITURE series** (One, Lite, Pro, Pro 2, Luma, Beast) — USB HID (`viture`)
//! - **Rokid series** (Air, Max, Max 2) — USB HID (`rokid`)
//! - **RayNeo / TCL series** (Air 1s, Air 2/2s, Air 3/3s, Air 4, GT) — USB HID (`rayneo`)

pub mod rayneo;
pub mod rokid;
pub mod viture;
pub mod xreal_air;
pub mod xreal_x1;

use crate::control::{GlassesCommand, GlassesState};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use tokio::io::unix::AsyncFd;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlassesBrand {
    Xreal,
    Viture,
    Rokid,
    RayNeo,
    Generic,
}

impl GlassesBrand {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xreal => "xreal",
            Self::Viture => "viture",
            Self::Rokid => "rokid",
            Self::RayNeo => "rayneo",
            Self::Generic => "generic",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Xreal => "XREAL",
            Self::Viture => "VITURE",
            Self::Rokid => "Rokid",
            Self::RayNeo => "RayNeo",
            Self::Generic => "AR Glasses",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlassesTransport {
    TcpX1,
    UsbHid,
    WebsocketXr,
}

impl GlassesTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TcpX1 => "tcp_x1",
            Self::UsbHid => "usb_hid",
            Self::WebsocketXr => "websocket_xr",
        }
    }
}

/// Capability matrix advertised over `holos.sock` so UIs (`holos-panel`, bar widget,
/// Holofacts, `parts`) adapt cleanly to any glasses brand without hardcoded vendor checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceCapabilities {
    pub dof: u8,
    pub has_imu: bool,
    pub has_mag: bool,
    pub has_brightness: bool,
    pub brightness_levels: Option<u8>,
    pub has_dimmer: bool,
    pub dimmer_levels: Option<u8>,
    pub has_color_temp: bool,
    pub has_ultrawide: bool,
    pub has_stabilizer: bool,
    pub has_mode_3d: bool,
    pub has_screen_size: bool,
    pub has_screen_distance: bool,
    pub has_auto_shutdown: bool,
    pub has_proximity_sleep: bool,
    pub has_proximity_sensor: bool,
    pub has_recenter: bool,
    pub has_hand_tracking: bool,
}

impl Default for DeviceCapabilities {
    fn default() -> Self {
        Self {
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
}

/// Static catalog entry for one supported AR glasses hardware model.
#[derive(Debug, Clone, Serialize)]
pub struct SupportedModel {
    pub brand: GlassesBrand,
    pub model: &'static str,
    pub vendor_id: u16,
    pub product_id: u16,
    pub transport: GlassesTransport,
    pub imu_hz: u32,
    pub audio_match: &'static str,
    pub display_match: &'static str,
    pub capabilities: DeviceCapabilities,
}

/// A live discovered AR glasses device attached to this host.
#[derive(Debug, Clone, Serialize)]
pub struct DetectedGlasses {
    pub brand: GlassesBrand,
    pub model: String,
    pub vendor_id: String,
    pub product_id: String,
    pub transport: GlassesTransport,
    pub interface: String,
    pub driver_name: String,
    pub peer: String,
    pub audio_match: String,
    pub display_match: String,
    pub capabilities: DeviceCapabilities,
}

/// Normalized sensor sample emitted by any AR glasses driver into Holos's fusion pipeline.
/// All axes are in Holos head frame (`+X = Right`, `+Y = Up`, `+Z = Back`).
#[derive(Debug, Clone, Copy)]
pub struct ImuSample {
    pub timestamp_ns: u64,
    pub gyro_rad_s: [f32; 3],
    pub accel_m_s2: [f32; 3],
    pub mag_ut: Option<[f32; 3]>,
    pub temperature_c: f32,
    pub device_id: Option<u64>,
    /// Optional hardware proximity sensor reading (`Some(true)` = worn, `Some(false)` = off).
    pub proximity_worn: Option<bool>,
}

/// Full catalog of all supported multi-brand AR glasses models.
pub fn supported_catalog() -> Vec<SupportedModel> {
    let mut out = Vec::new();
    out.extend(xreal_x1::catalog());
    out.extend(xreal_air::catalog());
    out.extend(viture::catalog());
    out.extend(rokid::catalog());
    out.extend(rayneo::catalog());
    out
}

/// All USB Vendor IDs recognized by Holos (lowercase hex).
pub const SUPPORTED_USB_VENDORS: &[&str] = &["3318", "35ca", "04d2", "1bbb", "3941"];

/// Discover all currently connected supported glasses across USB-net and USB-HID.
pub fn discover_all(imu_port: u16) -> Vec<DetectedGlasses> {
    let mut out = Vec::new();
    out.extend(xreal_x1::discover(imu_port));
    out.extend(discover_sysfs_hid_glasses());
    out
}

/// Returns `true` if any supported AR glasses USB device is physically attached in sysfs.
pub fn is_any_glasses_usb_present() -> bool {
    scan_usb_devices(Path::new("/sys/bus/usb/devices"))
        .into_iter()
        .any(|(vid, pid, _)| lookup_hid_model(vid, pid).is_some() || vid == 0x3318)
}

/// Scan `/sys/bus/usb/devices` for any supported USB HID glasses (non-X1 models).
pub fn discover_sysfs_hid_glasses() -> Vec<DetectedGlasses> {
    let mut found = Vec::new();
    for (vid, pid, prod) in scan_usb_devices(Path::new("/sys/bus/usb/devices")) {
        if let Some(spec) = lookup_hid_model(vid, pid) {
            let model = if prod.is_empty() {
                spec.model.to_string()
            } else {
                prod
            };
            found.push(DetectedGlasses {
                brand: spec.brand,
                model,
                vendor_id: format!("{vid:04x}"),
                product_id: format!("{pid:04x}"),
                transport: GlassesTransport::UsbHid,
                interface: format!("usb:{vid:04x}:{pid:04x}"),
                driver_name: match spec.brand {
                    GlassesBrand::Xreal => "xreal_air_hid".into(),
                    GlassesBrand::Viture => "viture_hid".into(),
                    GlassesBrand::Rokid => "rokid_hid".into(),
                    GlassesBrand::RayNeo => "rayneo_hid".into(),
                    GlassesBrand::Generic => "generic_hid".into(),
                },
                peer: format!("hid://{vid:04x}:{pid:04x}"),
                audio_match: spec.audio_match.into(),
                display_match: spec.display_match.into(),
                capabilities: spec.capabilities,
            });
        }
    }
    found
}

pub fn lookup_hid_model(vid: u16, pid: u16) -> Option<SupportedModel> {
    supported_catalog().into_iter().find(|m| {
        m.transport == GlassesTransport::UsbHid && m.vendor_id == vid && m.product_id == pid
    })
}

pub fn lookup_model_by_ids(vid: u16, pid: u16) -> Option<SupportedModel> {
    supported_catalog()
        .into_iter()
        .find(|m| m.vendor_id == vid && m.product_id == pid)
}

fn scan_usb_devices(sys_usb: &Path) -> Vec<(u16, u16, String)> {
    let Ok(entries) = fs::read_dir(sys_usb) else {
        return Vec::new();
    };
    let mut out = Vec::new();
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
        let product = read_trimmed(&dir.join("product")).unwrap_or_default();
        out.push((vid, pid, product));
    }
    out
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Query hardware state across any connected supported glasses brand.
pub async fn query_any_glasses_state() -> GlassesState {
    // Prefer XREAL X1 TCP control when an X1 link is available.
    if let Ok(mut client) = crate::control::GlassesControlClient::connect_discovered().await {
        return client.query_state().await;
    }

    // Fall back to USB HID drivers if a non-X1 pair is attached.
    for dev in discover_sysfs_hid_glasses() {
        let vid = u16::from_str_radix(&dev.vendor_id, 16).unwrap_or(0);
        let pid = u16::from_str_radix(&dev.product_id, 16).unwrap_or(0);
        let state = match dev.brand {
            GlassesBrand::Xreal => xreal_air::query_state(vid, pid, &dev.model),
            GlassesBrand::Viture => viture::query_state(vid, pid, &dev.model),
            GlassesBrand::Rokid => rokid::query_state(vid, pid, &dev.model),
            GlassesBrand::RayNeo => rayneo::query_state(vid, pid, &dev.model),
            GlassesBrand::Generic => None,
        };
        if let Some(st) = state {
            return st;
        }
    }

    GlassesState::default()
}

/// Execute a safe hardware control command against whichever supported glasses are connected.
pub async fn execute_any_glasses_command(cmd: GlassesCommand) -> Result<(), String> {
    // 1. XREAL X1 TCP 52999
    if !crate::discovery::discover_links(crate::discovery::DEFAULT_CONTROL_PORT).is_empty() {
        return crate::control::execute_when_ready(cmd).await;
    }

    // 2. USB HID brands
    let hid_devs = discover_sysfs_hid_glasses();
    if let Some(dev) = hid_devs.first() {
        let vid = u16::from_str_radix(&dev.vendor_id, 16).unwrap_or(0);
        let pid = u16::from_str_radix(&dev.product_id, 16).unwrap_or(0);
        return match dev.brand {
            GlassesBrand::Xreal => xreal_air::execute_command(vid, pid, cmd),
            GlassesBrand::Viture => viture::execute_command(vid, pid, cmd),
            GlassesBrand::Rokid => rokid::execute_command(vid, pid, cmd),
            GlassesBrand::RayNeo => rayneo::execute_command(vid, pid, cmd),
            GlassesBrand::Generic => Err("Generic HID glasses do not support write commands".into()),
        };
    }

    Err("No supported AR glasses connected".into())
}

/// Event-driven Linux `NETLINK_KOBJECT_UEVENT` monitor for zero-CPU USB HID hotplug wakeups.
pub struct UsbUeventWatcher {
    inner: Option<AsyncFd<OwnedFd>>,
}

impl UsbUeventWatcher {
    pub fn new() -> Self {
        match open_netlink_uevent() {
            // SAFETY: `fd` is an exclusively owned `OwnedFd` kept alive inside `AsyncFd`.
            Ok(fd) => match unsafe { AsyncFd::register(fd) } {
                Ok(async_fd) => Self {
                    inner: Some(async_fd),
                },
                Err(_) => Self { inner: None },
            },
            Err(_) => Self { inner: None },
        }
    }

    pub async fn wait_event(&self) {
        let Some(async_fd) = &self.inner else {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            return;
        };

        loop {
            let Ok(mut guard) = async_fd.readable().await else {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                return;
            };

            let mut relevant = false;
            let mut buf = [0u8; 4096];
            loop {
                let n = unsafe {
                    libc::recv(
                        async_fd.get_ref().as_raw_fd(),
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if n > 0 {
                    let text = String::from_utf8_lossy(&buf[..n as usize]);
                    if text.contains("SUBSYSTEM=usb") || text.contains("SUBSYSTEM=hidraw") {
                        relevant = true;
                    }
                } else {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::WouldBlock {
                        guard.clear_ready();
                    }
                    break;
                }
            }

            if relevant {
                return;
            }
        }
    }
}

impl Default for UsbUeventWatcher {
    fn default() -> Self {
        Self::new()
    }
}

fn open_netlink_uevent() -> io::Result<OwnedFd> {
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            libc::NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    addr.nl_pid = 0;
    addr.nl_groups = 1; // kernel uevents

    let rc = unsafe {
        libc::bind(
            owned.as_raw_fd(),
            &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(owned)
}

/// Start a blocking USB HID IMU stream on a dedicated OS thread, forwarding normalized
/// `ImuSample`s into the daemon's async loop until `stop` flips `true` or the device unplugs.
pub fn spawn_hid_stream(
    dev: DetectedGlasses,
    tx: tokio::sync::mpsc::Sender<ImuSample>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<Result<(), String>> {
    let vid = u16::from_str_radix(&dev.vendor_id, 16).unwrap_or(0);
    let pid = u16::from_str_radix(&dev.product_id, 16).unwrap_or(0);
    std::thread::Builder::new()
        .name(format!("holos-hid-{}", dev.brand.as_str()))
        .spawn(move || match dev.brand {
            GlassesBrand::Xreal => xreal_air::stream_imu(vid, pid, tx, stop),
            GlassesBrand::Viture => viture::stream_imu(vid, pid, tx, stop),
            GlassesBrand::Rokid => rokid::stream_imu(vid, pid, tx, stop),
            GlassesBrand::RayNeo => rayneo::stream_imu(vid, pid, tx, stop),
            GlassesBrand::Generic => Err("Unsupported generic HID glasses".into()),
        })
        .expect("spawn hid imu thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_covers_all_four_major_brands() {
        let cat = supported_catalog();
        assert!(cat.iter().any(|m| m.brand == GlassesBrand::Xreal && m.transport == GlassesTransport::TcpX1));
        assert!(cat.iter().any(|m| m.brand == GlassesBrand::Xreal && m.transport == GlassesTransport::UsbHid));
        assert!(cat.iter().any(|m| m.brand == GlassesBrand::Viture));
        assert!(cat.iter().any(|m| m.brand == GlassesBrand::Rokid));
        assert!(cat.iter().any(|m| m.brand == GlassesBrand::RayNeo));
    }

    #[test]
    fn lookup_identifies_known_hid_models() {
        let air2_pro = lookup_hid_model(0x3318, 0x0432).expect("XREAL Air 2 Pro");
        assert!(air2_pro.capabilities.has_dimmer);
        let viture_pro = lookup_hid_model(0x35ca, 0x101d).expect("VITURE Pro");
        assert_eq!(viture_pro.brand, GlassesBrand::Viture);
        assert!(viture_pro.capabilities.has_dimmer);
        let rokid_max = lookup_hid_model(0x04d2, 0x162d).expect("Rokid Max");
        assert_eq!(rokid_max.brand, GlassesBrand::Rokid);
        let rayneo = lookup_hid_model(0x1bbb, 0xaf50).expect("RayNeo Air");
        assert_eq!(rayneo.brand, GlassesBrand::RayNeo);
    }

    #[tokio::test]
    async fn usb_uevent_watcher_opens_without_root() {
        let watcher = UsbUeventWatcher::new();
        assert!(watcher.inner.is_some());
    }
}
