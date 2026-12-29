//! Zero-dependency pure-Rust Linux V4L2 webcam enumeration and mmap frame capture.
//!
//! Supports both:
//! - `NV12` (Y/UV 4:2:0 — native format of Apple Silicon `apple-isp` FaceTime HD Camera)
//! - `YUYV` (4:2:2 packed — standard ThinkPad / USB UVC webcams)
//!
//! Releases the file descriptor and turns off the camera LED immediately on `Drop`.

use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
const V4L2_MEMORY_MMAP: u32 = 1;
const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
const V4L2_CAP_STREAMING: u32 = 0x0400_0000;
const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
const FOURCC_YUYV: u32 = u32::from_le_bytes(*b"YUYV");

// Linux generic ioctl request numbers for V4L2 (identical on x86_64 and aarch64)
const VIDIOC_QUERYCAP: libc::c_ulong = 0x8068_5600;
const VIDIOC_ENUM_FMT: libc::c_ulong = 0xC040_5602;
const VIDIOC_S_FMT: libc::c_ulong = 0xC0D0_5605;
const VIDIOC_REQBUFS: libc::c_ulong = 0xC014_5608;
const VIDIOC_QUERYBUF: libc::c_ulong = 0xC058_5609;
const VIDIOC_QBUF: libc::c_ulong = 0xC058_560F;
const VIDIOC_DQBUF: libc::c_ulong = 0xC058_5611;
const VIDIOC_STREAMON: libc::c_ulong = 0x4004_5612;
const VIDIOC_STREAMOFF: libc::c_ulong = 0x4004_5613;

#[repr(C)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct V4l2FmtDesc {
    index: u32,
    buf_type: u32,
    flags: u32,
    description: [u8; 32],
    pixelformat: u32,
    mbus_code: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

#[repr(C)]
struct V4l2Format {
    buf_type: u32,
    _pad: u32,
    pix: V4l2PixFormat,
    _raw_tail: [u8; 200 - std::mem::size_of::<V4l2PixFormat>()],
}

#[repr(C)]
struct V4l2RequestBuffers {
    count: u32,
    buf_type: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
struct V4l2Timeval {
    tv_sec: i64,
    tv_usec: i64,
}

#[repr(C)]
struct V4l2Timecode {
    type_: u32,
    flags: u32,
    frames: u8,
    seconds: u8,
    minutes: u8,
    hours: u8,
    userbits: [u8; 4],
}

#[repr(C)]
struct V4l2Buffer {
    index: u32,
    buf_type: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    _pad0: u32,
    timestamp: V4l2Timeval,
    timecode: V4l2Timecode,
    sequence: u32,
    memory: u32,
    m_offset: u64,
    length: u32,
    reserved2: u32,
    request_fd: i32,
    _pad1: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct CameraInfo {
    pub path: String,
    pub card: String,
    pub driver: String,
    pub formats: Vec<String>,
}

fn cstr_to_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn fourcc_to_string(f: u32) -> String {
    String::from_utf8_lossy(&f.to_le_bytes()).into_owned()
}

/// Enumerate real V4L2 video capture cameras on `/dev/video*` (skips codecs/ISPs without capture).
pub fn list_cameras() -> Vec<CameraInfo> {
    let Ok(entries) = fs::read_dir("/dev") else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("video"))
        })
        .collect();
    paths.sort();

    let mut out = Vec::new();
    for path in paths {
        let Ok(file) = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        else {
            continue;
        };
        let mut cap: V4l2Capability = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_QUERYCAP, &mut cap) } != 0 {
            continue;
        }
        let eff_caps = if cap.capabilities & V4L2_CAP_DEVICE_CAPS != 0 {
            cap.device_caps
        } else {
            cap.capabilities
        };
        if eff_caps & (V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING)
            != (V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING)
        {
            continue;
        }

        let mut formats = Vec::new();
        for idx in 0..16 {
            let mut desc: V4l2FmtDesc = unsafe { std::mem::zeroed() };
            desc.index = idx;
            desc.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_ENUM_FMT, &mut desc) } != 0 {
                break;
            }
            formats.push(fourcc_to_string(desc.pixelformat));
        }
        if formats.is_empty() {
            continue;
        }

        out.push(CameraInfo {
            path: path.display().to_string(),
            card: cstr_to_string(&cap.card),
            driver: cstr_to_string(&cap.driver),
            formats,
        });
    }
    out
}

struct MmapBuf {
    ptr: *mut u8,
    len: usize,
}

unsafe impl Send for MmapBuf {}

// Also unmaps buffers if a later QUERYBUF, QBUF or STREAMON fails during open.
impl Drop for MmapBuf {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

fn retry_busy<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for attempt in 0..6 {
        match op() {
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) && attempt < 5 => {
                std::thread::sleep(std::time::Duration::from_millis(60))
            }
            result => return result,
        }
    }
    unreachable!()
}

// Minimum valid payload, allowing padding between rows but not requiring it
// after the final row. Both formats store chroma in complete pixel pairs.
fn layout(fmt: u32, w: usize, h: usize, stride: usize) -> Option<(usize, usize)> {
    if w == 0 || h == 0 {
        return None;
    }
    let pairs = w.div_ceil(2);
    let (row, rows) = match fmt {
        FOURCC_NV12 => (pairs.checked_mul(2)?, h.checked_add(h.div_ceil(2))?),
        FOURCC_YUYV => (pairs.checked_mul(4)?, h),
        _ => return None,
    };
    if stride < row {
        return None;
    }
    Some((
        stride.checked_mul(rows - 1)?.checked_add(row)?,
        w.checked_mul(h)?.checked_mul(3)?,
    ))
}

pub struct V4l2Camera {
    file: File,
    bufs: Vec<MmapBuf>,
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixelformat: u32,
    streaming: bool,
    payload: usize,
}

impl V4l2Camera {
    pub fn open(device: Option<&str>, req_w: u32, req_h: u32) -> Result<Self, String> {
        let path = match device.filter(|s| !s.is_empty() && *s != "auto") {
            Some(p) => p.to_string(),
            None => list_cameras()
                .into_iter()
                .find(|c| c.formats.iter().any(|f| f == "NV12" || f == "YUYV"))
                .or_else(|| list_cameras().into_iter().next())
                .map(|c| c.path)
                .ok_or_else(|| "No V4L2 capture camera found under /dev/video*".to_string())?,
        };

        let busy = |e: io::Error| match e.raw_os_error() {
            Some(libc::EBUSY) => format!("Camera {path} is busy (in use by another app)"),
            _ => format!("Camera {path}: {e}"),
        };
        let file = retry_busy(|| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
        })
        .map_err(busy)?;

        let mut pix = retry_busy(|| {
            let mut last_err = None;
            for fourcc in [FOURCC_NV12, FOURCC_YUYV] {
                let mut fmt: V4l2Format = unsafe { std::mem::zeroed() };
                fmt.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                fmt.pix.width = req_w;
                fmt.pix.height = req_h;
                fmt.pix.pixelformat = fourcc;
                if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_S_FMT, &mut fmt) } == 0 {
                    if matches!(fmt.pix.pixelformat, FOURCC_NV12 | FOURCC_YUYV) {
                        return Ok(fmt.pix);
                    }
                } else {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EBUSY) {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
            Err(last_err.unwrap_or_else(|| io::Error::other("NV12 and YUYV unsupported")))
        })
        .map_err(busy)?;
        if pix.bytesperline == 0 {
            let pair_bytes = if pix.pixelformat == FOURCC_NV12 { 2 } else { 4 };
            pix.bytesperline = pix
                .width
                .div_ceil(2)
                .checked_mul(pair_bytes)
                .ok_or("Invalid video width")?;
        }
        let (payload, _) = layout(
            pix.pixelformat,
            pix.width as usize,
            pix.height as usize,
            pix.bytesperline as usize,
        )
        .filter(|(bytes, _)| *bytes <= u32::MAX as usize)
        .ok_or_else(|| format!("Invalid frame dimensions or stride on {path}"))?;
        let req = retry_busy(|| {
            let mut req: V4l2RequestBuffers = unsafe { std::mem::zeroed() };
            req.count = 4;
            req.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            req.memory = V4L2_MEMORY_MMAP;
            if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_REQBUFS, &mut req) } != 0 {
                Err(io::Error::last_os_error())
            } else if req.count == 0 {
                Err(io::Error::other("VIDIOC_REQBUFS returned no buffers"))
            } else {
                Ok(req)
            }
        })
        .map_err(busy)?;

        let mut bufs = Vec::with_capacity(req.count as usize);
        for idx in 0..req.count {
            let mut buf: V4l2Buffer = unsafe { std::mem::zeroed() };
            buf.index = idx;
            buf.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            buf.memory = V4L2_MEMORY_MMAP;
            if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_QUERYBUF, &mut buf) } != 0 {
                return Err(format!(
                    "VIDIOC_QUERYBUF failed: {}",
                    io::Error::last_os_error()
                ));
            }
            if (buf.length as usize) < payload {
                return Err(format!("Short capture buffer on {path}"));
            }
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    buf.length as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    buf.m_offset as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(format!("mmap failed: {}", io::Error::last_os_error()));
            }
            bufs.push(MmapBuf {
                ptr: ptr as *mut u8,
                len: buf.length as usize,
            });
            let mut qbuf: V4l2Buffer = unsafe { std::mem::zeroed() };
            qbuf.index = idx;
            qbuf.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            qbuf.memory = V4L2_MEMORY_MMAP;
            if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_QBUF, &mut qbuf) } != 0 {
                return Err(format!(
                    "VIDIOC_QBUF failed: {}",
                    io::Error::last_os_error()
                ));
            }
        }

        let mut buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_STREAMON, &mut buf_type) } != 0 {
            return Err(format!(
                "VIDIOC_STREAMON failed on {path}: {}",
                io::Error::last_os_error()
            ));
        }

        Ok(Self {
            file,
            bufs,
            path,
            width: pix.width,
            height: pix.height,
            stride: pix.bytesperline,
            payload,
            pixelformat: pix.pixelformat,
            streaming: true,
        })
    }

    /// Dequeue one raw NV12/YUYV frame, copy it into `raw_out`, and immediately re-queue
    /// the kernel buffer with a clean `V4l2Buffer`. Fast (<0.2 ms) so real-time ISP drivers
    /// like Apple Silicon `apple-isp` never starve and stall their DMA ring.
    pub fn read_raw_frame(
        &mut self,
        raw_out: &mut Vec<u8>,
        timeout_ms: i32,
    ) -> Result<bool, String> {
        let mut pfd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc == 0 {
            return Ok(false);
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(format!("camera poll error: {err}"));
        }
        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(format!(
                "camera poll device error (revents=0x{:x})",
                pfd.revents
            ));
        }

        if pfd.revents & libc::POLLIN == 0 {
            return Ok(false);
        }
        let mut buf: V4l2Buffer = unsafe { std::mem::zeroed() };
        buf.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        buf.memory = V4L2_MEMORY_MMAP;
        if unsafe { libc::ioctl(self.file.as_raw_fd(), VIDIOC_DQBUF, &mut buf) } != 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Ok(false);
            }
            return Err(format!("VIDIOC_DQBUF failed: {err}"));
        }

        let idx = buf.index;
        let slot = self
            .bufs
            .get(idx as usize)
            .ok_or_else(|| format!("Invalid buffer index {idx}"))?;
        const V4L2_BUF_FLAG_ERROR: u32 = 0x0040;
        let copied = buf.flags & V4L2_BUF_FLAG_ERROR == 0
            && (self.payload..=slot.len).contains(&(buf.bytesused as usize));
        if copied {
            let slice = unsafe { std::slice::from_raw_parts(slot.ptr, self.payload) };
            raw_out.clear();
            raw_out.extend_from_slice(slice);
        }

        // Always re-queue with a freshly zeroed V4l2Buffer and propagate errors so buffers
        // are never silently leaked from the kernel ring.
        let mut qbuf: V4l2Buffer = unsafe { std::mem::zeroed() };
        qbuf.index = idx;
        qbuf.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        qbuf.memory = V4L2_MEMORY_MMAP;
        if unsafe { libc::ioctl(self.file.as_raw_fd(), VIDIOC_QBUF, &mut qbuf) } != 0 {
            return Err(format!(
                "VIDIOC_QBUF failed for buffer {idx}: {}",
                io::Error::last_os_error()
            ));
        }

        Ok(copied)
    }

    /// Capture one frame and write RGB24 pixels (mirrored horizontally for natural hand control)
    /// into `rgb_out` (resized to `width * height * 3`).
    pub fn read_rgb_frame(
        &mut self,
        rgb_out: &mut Vec<u8>,
        timeout_ms: i32,
    ) -> Result<bool, String> {
        let mut raw = Vec::new();
        if !self.read_raw_frame(&mut raw, timeout_ms)? {
            return Ok(false);
        }
        decode_raw_to_rgb_mirrored(
            self.pixelformat,
            &raw,
            self.width as usize,
            self.height as usize,
            self.stride as usize,
            rgb_out,
        );
        Ok(true)
    }
}

/// Convert raw NV12 or YUYV bytes into horizontally mirrored RGB24 pixels.
pub fn decode_raw_to_rgb_mirrored(
    pixelformat: u32,
    raw: &[u8],
    w: usize,
    h: usize,
    stride: usize,
    rgb_out: &mut Vec<u8>,
) {
    let Some((_, len)) =
        layout(pixelformat, w, h, stride).filter(|(needed, _)| raw.len() >= *needed)
    else {
        rgb_out.clear();
        return;
    };
    rgb_out.resize(len, 0);
    match pixelformat {
        FOURCC_NV12 => nv12_to_rgb_mirrored(raw, w, h, stride, rgb_out),
        FOURCC_YUYV => yuyv_to_rgb_mirrored(raw, w, h, stride, rgb_out),
        _ => {}
    }
}

impl Drop for V4l2Camera {
    fn drop(&mut self) {
        if self.streaming {
            let mut buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            let _ = unsafe { libc::ioctl(self.file.as_raw_fd(), VIDIOC_STREAMOFF, &mut buf_type) };
            self.streaming = false;
        }
        self.bufs.clear();
    }
}

#[inline]
fn yuv_to_rgb(y: i32, u: i32, v: i32) -> [u8; 3] {
    let c = (y - 16).max(0);
    let d = u - 128;
    let e = v - 128;
    let r = (298 * c + 409 * e + 128) >> 8;
    let g = (298 * c - 100 * d - 208 * e + 128) >> 8;
    let b = (298 * c + 516 * d + 128) >> 8;
    [
        r.clamp(0, 255) as u8,
        g.clamp(0, 255) as u8,
        b.clamp(0, 255) as u8,
    ]
}

pub fn nv12_to_rgb_mirrored(nv12: &[u8], w: usize, h: usize, stride: usize, out: &mut [u8]) {
    if !layout(FOURCC_NV12, w, h, stride).is_some_and(|(n, m)| nv12.len() >= n && out.len() >= m) {
        return;
    }
    let y_plane_len = stride * h;
    let uv_plane = &nv12[y_plane_len..];
    for row in 0..h {
        let y_row = &nv12[row * stride..row * stride + w];
        let uv_row = &uv_plane[(row / 2) * stride..];
        let dst_row = &mut out[row * w * 3..(row + 1) * w * 3];
        for col in 0..w {
            let y = y_row[col] as i32;
            let uv_idx = col & !1;
            let u = uv_row[uv_idx] as i32;
            let v = uv_row[uv_idx + 1] as i32;
            let rgb = yuv_to_rgb(y, u, v);
            let dst = (w - 1 - col) * 3;
            dst_row[dst] = rgb[0];
            dst_row[dst + 1] = rgb[1];
            dst_row[dst + 2] = rgb[2];
        }
    }
}

pub fn yuyv_to_rgb_mirrored(yuyv: &[u8], w: usize, h: usize, stride: usize, out: &mut [u8]) {
    if !layout(FOURCC_YUYV, w, h, stride).is_some_and(|(n, m)| yuyv.len() >= n && out.len() >= m) {
        return;
    }
    for row in 0..h {
        let src = &yuyv[row * stride..];
        let dst_row = &mut out[row * w * 3..(row + 1) * w * 3];
        let mut col = 0;
        while col < w {
            let i = col * 2;
            let y0 = src[i] as i32;
            let u = src[i + 1] as i32;
            let y1 = src[i + 2] as i32;
            let v = src[i + 3] as i32;
            let rgb0 = yuv_to_rgb(y0, u, v);
            let rgb1 = yuv_to_rgb(y1, u, v);
            let d0 = (w - 1 - col) * 3;

            dst_row[d0..d0 + 3].copy_from_slice(&rgb0);
            if col + 1 < w {
                dst_row[d0 - 3..d0].copy_from_slice(&rgb1);
            }
            col += 2;
        }
    }
}

pub fn default_device_exists() -> bool {
    Path::new("/dev/video0").exists() || !list_cameras().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_nv12_neutral_gray_correctly() {
        let (w, h) = (4, 4);
        let mut nv12 = vec![128u8; w * h + w * (h / 2)];
        // Bright pixel at top-left (col=0, row=0) -> mirrored to top-right (col=3, row=0)
        nv12[0] = 235;
        let mut rgb = vec![0u8; w * h * 3];
        nv12_to_rgb_mirrored(&nv12, w, h, w, &mut rgb);
        let tr = 3 * 3;
        assert!(rgb[tr] > 240 && rgb[tr + 1] > 240 && rgb[tr + 2] > 240);
    }

    #[test]
    fn padded_pairs_and_truncated_frames() {
        let mut rgb = vec![1; 42];
        decode_raw_to_rgb_mirrored(
            FOURCC_NV12,
            &[235, 0, 16, 0, 235, 0, 128, 128, 128, 128],
            1,
            3,
            2,
            &mut rgb,
        );
        assert_eq!(rgb, [255, 255, 255, 0, 0, 0, 255, 255, 255]);
        decode_raw_to_rgb_mirrored(
            FOURCC_YUYV,
            &[235, 128, 16, 128, 100, 128, 0, 128],
            3,
            1,
            8,
            &mut rgb,
        );
        assert_eq!(rgb, [98, 98, 98, 0, 0, 0, 255, 255, 255]);
        for (fmt, w, h, stride) in [
            (FOURCC_NV12, 1, 3, 1),
            (FOURCC_NV12, 4, 3, 4),
            (FOURCC_YUYV, 3, 1, 6),
            (0, 1, 1, 2),
            (FOURCC_NV12, usize::MAX, 2, usize::MAX),
            (FOURCC_YUYV, 2, usize::MAX, 4),
        ] {
            decode_raw_to_rgb_mirrored(fmt, &[128; 8], w, h, stride, &mut rgb);
            assert!(rgb.is_empty());
        }
    }

    #[test]
    fn retries_only_busy() {
        let mut calls = 0;
        let err = retry_busy::<()>(|| {
            calls += 1;
            Err(io::Error::from_raw_os_error(if calls == 1 {
                libc::EBUSY
            } else {
                libc::EINVAL
            }))
        })
        .unwrap_err();
        assert_eq!((calls, err.raw_os_error()), (2, Some(libc::EINVAL)));
    }

    #[test]
    fn struct_sizes_match_linux_v4l2_abi() {
        assert_eq!(std::mem::size_of::<V4l2Capability>(), 104);
        assert_eq!(std::mem::size_of::<V4l2FmtDesc>(), 64);
        assert_eq!(std::mem::size_of::<V4l2Format>(), 208);
        assert_eq!(std::mem::size_of::<V4l2RequestBuffers>(), 20);
        assert_eq!(std::mem::size_of::<V4l2Buffer>(), 88);
    }
}
