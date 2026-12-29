//! Zero-extra-crate low-latency Linux audio capture (`16 kHz` mono `f32`, `10 ms` hops).
//!
//! Capture priority:
//! 1. Dynamic `libpulse-simple.so.0` (`libc::dlopen`) talking directly to PipeWire's PulseAudio
//!    server with a `10 ms` (`640`-byte) recording fragment — zero subprocess overhead, zero
//!    build-time C header dependencies, transparent PipeWire client name `"holos-acoustic"`.
//! 2. Automatic subprocess fallback: `pw-record` -> `parecord` -> `arecord` raw `f32le` pipe.
//!
//! Privacy guarantee: streams are only opened on explicit demand and immediately closed/killed
//! on `Drop`, turning off the hardware microphone indicator cleanly.

use crate::acoustic::dsp::{HOP_SAMPLES, SAMPLE_RATE};
use serde::Serialize;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Read;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AudioSourceInfo {
    pub name: String,
    pub description: String,
    pub state: String,
    pub sample_spec: String,
    pub is_default: bool,
    pub is_monitor: bool,
}

/// Enumerate PipeWire / PulseAudio capture sources via `pactl --format=json list sources`.
/// Monitor sources (`.monitor`) are excluded unless `include_monitors` is true.
pub fn list_audio_sources(include_monitors: bool) -> Vec<AudioSourceInfo> {
    let default_name = Command::new("pactl")
        .arg("get-default-source")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let out = match Command::new("pactl")
        .args(["--format=json", "list", "sources"])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };

    parse_pactl_sources(&out.stdout, default_name.as_deref(), include_monitors)
}

pub fn parse_pactl_sources(
    json_bytes: &[u8],
    default_name: Option<&str>,
    include_monitors: bool,
) -> Vec<AudioSourceInfo> {
    let Ok(arr) = serde_json::from_slice::<Vec<serde_json::Value>>(json_bytes) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let is_monitor = name.ends_with(".monitor")
            || item
                .get("monitor_source_of")
                .and_then(|v| v.as_str())
                .is_some();
        if is_monitor && !include_monitors {
            continue;
        }
        let description = item
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or(name)
            .to_string();
        let state = item
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("UNKNOWN")
            .to_string();
        let sample_spec = item
            .get("sample_specification")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let is_default = default_name.is_some_and(|d| d == name);
        out.push(AudioSourceInfo {
            name: name.to_string(),
            description,
            state,
            sample_spec,
            is_default,
            is_monitor,
        });
    }
    // Sort default source first for clean CLI display.
    out.sort_by(|a, b| b.is_default.cmp(&a.is_default).then(a.name.cmp(&b.name)));
    out
}

/// Active low-latency microphone capture handle yielding 10 ms mono `f32` hops.
pub struct AudioCapture {
    backend: CaptureBackend,
    /// Interrupt handle allowing `stop_capture()` to immediately terminate a blocking subprocess
    /// capture child from another thread (`kill(pid, SIGKILL)`).
    child_pid: Arc<AtomicI32>,
    pub source_label: String,
    pub backend_name: &'static str,
}

enum CaptureBackend {
    PulseSimple(PulseSimpleStream),
    Subprocess {
        child: Child,
        stdout: ChildStdout,
        byte_buf: Vec<u8>,
    },
}

impl AudioCapture {
    /// Open a 16 kHz mono `f32` low-latency capture stream.
    /// `device` = `None` or `Some("auto" | "default" | "")` uses the PipeWire default source.
    pub fn open(device: Option<&str>) -> Result<Self, String> {
        Self::open_with_cancel_slot(device, Arc::new(AtomicI32::new(0)))
    }

    pub fn open_with_cancel_slot(
        device: Option<&str>,
        child_pid: Arc<AtomicI32>,
    ) -> Result<Self, String> {
        child_pid.store(0, Ordering::Relaxed);
        let explicit = device
            .map(str::trim)
            .filter(|d| !d.is_empty() && !d.eq_ignore_ascii_case("auto") && !d.eq_ignore_ascii_case("default"));

        let label = explicit.map(str::to_string).unwrap_or_else(|| {
            list_audio_sources(false)
                .into_iter()
                .find(|s| s.is_default)
                .map(|s| s.name)
                .unwrap_or_else(|| "default".into())
        });

        let mut errors = Vec::new();

        // 1. Primary: libpulse-simple.so.0 (PipeWire-Pulse native, 10 ms fragment, zero child process).
        match PulseSimpleStream::open(explicit) {
            Ok(stream) => {
                return Ok(Self {
                    backend: CaptureBackend::PulseSimple(stream),
                    child_pid,
                    source_label: label,
                    backend_name: "pipewire-pulse",
                });
            }
            Err(e) => errors.push(format!("libpulse-simple: {e}")),
        }

        // 2. Fallback: pw-record raw stream (verify child stays alive after spawn).
        match spawn_and_verify(|| spawn_pw_record(explicit)) {
            Ok((child, stdout)) => {
                child_pid.store(child.id() as i32, Ordering::Relaxed);
                return Ok(Self {
                    backend: CaptureBackend::Subprocess {
                        child,
                        stdout,
                        byte_buf: vec![0u8; HOP_SAMPLES * 4],
                    },
                    child_pid,
                    source_label: label,
                    backend_name: "pw-record",
                });
            }
            Err(e) => errors.push(format!("pw-record: {e}")),
        }

        // 3. Fallback: parecord raw stream.
        match spawn_and_verify(|| spawn_parecord(explicit)) {
            Ok((child, stdout)) => {
                child_pid.store(child.id() as i32, Ordering::Relaxed);
                return Ok(Self {
                    backend: CaptureBackend::Subprocess {
                        child,
                        stdout,
                        byte_buf: vec![0u8; HOP_SAMPLES * 4],
                    },
                    child_pid,
                    source_label: label,
                    backend_name: "parecord",
                });
            }
            Err(e) => errors.push(format!("parecord: {e}")),
        }

        // 4. Last-resort ALSA capture (`arecord`) — only pass ALSA-shaped device names, never Pulse names.
        let alsa_dev = explicit.filter(|d| {
            d.starts_with("hw:")
                || d.starts_with("plughw:")
                || d.starts_with("default")
                || d.starts_with("pipewire")
                || d.starts_with("pulse")
        });
        match spawn_and_verify(|| spawn_arecord(alsa_dev)) {
            Ok((child, stdout)) => {
                child_pid.store(child.id() as i32, Ordering::Relaxed);
                return Ok(Self {
                    backend: CaptureBackend::Subprocess {
                        child,
                        stdout,
                        byte_buf: vec![0u8; HOP_SAMPLES * 4],
                    },
                    child_pid,
                    source_label: label,
                    backend_name: "arecord",
                });
            }
            Err(e) => errors.push(format!("arecord: {e}")),
        }

        Err(format!(
            "Failed to open microphone capture stream ({})",
            errors.join("; ")
        ))
    }

    /// Read one exact 10 ms hop (`160` mono `f32` samples) into `out`.
    pub fn read_hop(&mut self, out: &mut [f32; HOP_SAMPLES]) -> Result<(), String> {
        match &mut self.backend {
            CaptureBackend::PulseSimple(ps) => ps.read_hop(out),
            CaptureBackend::Subprocess {
                stdout, byte_buf, ..
            } => {
                stdout
                    .read_exact(byte_buf)
                    .map_err(|e| format!("Audio stream read ended: {e}"))?;
                for (slot, chunk) in out.iter_mut().zip(byte_buf.chunks_exact(4)) {
                    *slot = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                }
                Ok(())
            }
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.child_pid.store(0, Ordering::Relaxed);
    }
}

impl Drop for CaptureBackend {
    fn drop(&mut self) {
        if let CaptureBackend::Subprocess { child, .. } = self {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Immediately signal an active subprocess capture backend (if any) so a blocked `read_exact` unblocks.
pub fn cancel_subprocess_capture(child_pid: &AtomicI32) {
    let pid = child_pid.swap(0, Ordering::Relaxed);
    if pid > 0 {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

fn spawn_and_verify<F>(spawn_fn: F) -> Result<(Child, ChildStdout), String>
where
    F: FnOnce() -> Result<(Child, ChildStdout), String>,
{
    let (mut child, stdout) = spawn_fn()?;
    // Give the recorder a brief moment to fail fast if the audio server or target is missing.
    std::thread::sleep(std::time::Duration::from_millis(25));
    if let Ok(Some(status)) = child.try_wait() {
        return Err(format!("exited immediately with {status}"));
    }
    Ok((child, stdout))
}

// ---------------------------------------------------------------------------
// Dynamic `libpulse-simple.so.0` FFI (zero build-time C dependencies)
// ---------------------------------------------------------------------------

const PA_SAMPLE_FLOAT32LE: c_int = 5;
const PA_STREAM_RECORD: c_int = 2;

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type PaSimpleNewFn = unsafe extern "C" fn(
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const PaSampleSpec,
    map: *const c_void,
    attr: *const PaBufferAttr,
    error: *mut c_int,
) -> *mut c_void;

type PaSimpleReadFn = unsafe extern "C" fn(
    s: *mut c_void,
    data: *mut c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;

type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut c_void);

type PaStrerrorFn = unsafe extern "C" fn(error: c_int) -> *const c_char;

struct PulseSimpleStream {
    lib_handle: *mut c_void,
    pa_handle: *mut c_void,
    read_fn: PaSimpleReadFn,
    free_fn: PaSimpleFreeFn,
    strerror_fn: Option<PaStrerrorFn>,
}

// SAFETY: `PulseSimpleStream` owns its opaque `pa_simple*` and is exclusively used by one capture thread.
unsafe impl Send for PulseSimpleStream {}

impl PulseSimpleStream {
    fn open(device: Option<&str>) -> Result<Self, String> {
        let lib_name = CString::new("libpulse-simple.so.0").unwrap();
        let lib_handle = unsafe { libc::dlopen(lib_name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if lib_handle.is_null() {
            return Err("libpulse-simple.so.0 not available".into());
        }

        let load_sym = |name: &str| -> Result<*mut c_void, String> {
            let cname = CString::new(name).unwrap();
            let ptr = unsafe { libc::dlsym(lib_handle, cname.as_ptr()) };
            if ptr.is_null() {
                Err(format!("missing symbol {name}"))
            } else {
                Ok(ptr)
            }
        };

        let new_ptr = match load_sym("pa_simple_new") {
            Ok(p) => p,
            Err(e) => {
                unsafe { libc::dlclose(lib_handle) };
                return Err(e);
            }
        };
        let read_ptr = match load_sym("pa_simple_read") {
            Ok(p) => p,
            Err(e) => {
                unsafe { libc::dlclose(lib_handle) };
                return Err(e);
            }
        };
        let free_ptr = match load_sym("pa_simple_free") {
            Ok(p) => p,
            Err(e) => {
                unsafe { libc::dlclose(lib_handle) };
                return Err(e);
            }
        };
        let strerror_fn: Option<PaStrerrorFn> = load_sym("pa_strerror")
            .ok()
            .map(|p| unsafe { std::mem::transmute::<*mut c_void, PaStrerrorFn>(p) });

        let new_fn: PaSimpleNewFn = unsafe { std::mem::transmute(new_ptr) };
        let read_fn: PaSimpleReadFn = unsafe { std::mem::transmute(read_ptr) };
        let free_fn: PaSimpleFreeFn = unsafe { std::mem::transmute(free_ptr) };

        let app_name = CString::new("holos-acoustic").unwrap();
        let stream_name = CString::new("Holos Acoustic Triggers").unwrap();
        let dev_c = device.and_then(|d| CString::new(d).ok());

        let ss = PaSampleSpec {
            format: PA_SAMPLE_FLOAT32LE,
            rate: SAMPLE_RATE,
            channels: 1,
        };
        // 10 ms recording fragment (160 f32 samples = 640 bytes) for sub-40 ms trigger latency.
        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: (HOP_SAMPLES * 4) as u32,
        };

        let mut err_code: c_int = 0;
        let pa_handle = unsafe {
            new_fn(
                ptr::null(),
                app_name.as_ptr(),
                PA_STREAM_RECORD,
                dev_c.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
                stream_name.as_ptr(),
                &ss,
                ptr::null(),
                &attr,
                &mut err_code,
            )
        };

        if pa_handle.is_null() {
            let msg = format_pa_error(strerror_fn, err_code);
            unsafe { libc::dlclose(lib_handle) };
            return Err(msg);
        }

        Ok(Self {
            lib_handle,
            pa_handle,
            read_fn,
            free_fn,
            strerror_fn,
        })
    }

    fn read_hop(&mut self, out: &mut [f32; HOP_SAMPLES]) -> Result<(), String> {
        let mut err_code: c_int = 0;
        let rc = unsafe {
            (self.read_fn)(
                self.pa_handle,
                out.as_mut_ptr() as *mut c_void,
                HOP_SAMPLES * std::mem::size_of::<f32>(),
                &mut err_code,
            )
        };
        if rc < 0 {
            Err(format_pa_error(self.strerror_fn, err_code))
        } else {
            Ok(())
        }
    }
}

impl Drop for PulseSimpleStream {
    fn drop(&mut self) {
        unsafe {
            if !self.pa_handle.is_null() {
                (self.free_fn)(self.pa_handle);
                self.pa_handle = ptr::null_mut();
            }
            if !self.lib_handle.is_null() {
                libc::dlclose(self.lib_handle);
                self.lib_handle = ptr::null_mut();
            }
        }
    }
}

fn format_pa_error(strerror_fn: Option<PaStrerrorFn>, err: c_int) -> String {
    if let Some(f) = strerror_fn {
        let ptr = unsafe { f(err) };
        if !ptr.is_null() {
            if let Ok(s) = unsafe { CStr::from_ptr(ptr) }.to_str() {
                return s.to_string();
            }
        }
    }
    format!("PulseAudio error code {err}")
}

fn spawn_pw_record(device: Option<&str>) -> Result<(Child, ChildStdout), String> {
    let mut cmd = Command::new("pw-record");
    cmd.args([
        "--raw",
        "--rate",
        &SAMPLE_RATE.to_string(),
        "--channels",
        "1",
        "--format",
        "f32",
        "--latency",
        "10ms",
    ]);
    if let Some(dev) = device {
        cmd.args(["--target", dev]);
    }
    cmd.arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "pw-record stdout unavailable".to_string())?;
    Ok((child, stdout))
}

fn spawn_parecord(device: Option<&str>) -> Result<(Child, ChildStdout), String> {
    let mut cmd = Command::new("parecord");
    cmd.args([
        "--raw",
        "--client-name=holos-acoustic",
        "--stream-name=Holos Acoustic Triggers",
        &format!("--rate={SAMPLE_RATE}"),
        "--channels=1",
        "--format=float32le",
        "--latency-msec=10",
        "--process-time-msec=10",
    ]);
    if let Some(dev) = device {
        cmd.args(["-d", dev]);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "parecord stdout unavailable".to_string())?;
    Ok((child, stdout))
}

fn spawn_arecord(device: Option<&str>) -> Result<(Child, ChildStdout), String> {
    let mut cmd = Command::new("arecord");
    cmd.args([
        "-q",
        "-t",
        "raw",
        "-r",
        &SAMPLE_RATE.to_string(),
        "-c",
        "1",
        "-f",
        "FLOAT_LE",
        "--period-time=10000",
        "--buffer-time=40000",
    ]);
    if let Some(dev) = device {
        cmd.args(["-D", dev]);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "arecord stdout unavailable".to_string())?;
    Ok((child, stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pactl_sources_and_filters_monitors() {
        let json = br#"[
          {"name":"alsa_output.foo.monitor","description":"Monitor of Speakers","state":"SUSPENDED","sample_specification":"float32le 2ch 48000Hz"},
          {"name":"effect_output.j316-mic","description":"MacBook Microphone (Mono)","state":"SUSPENDED","sample_specification":"float32le 1ch 48000Hz"},
          {"name":"omarchy_asahi_mic","description":"MacBook Microphone","state":"RUNNING","sample_specification":"float32le 2ch 48000Hz"}
        ]"#;
        let srcs = parse_pactl_sources(json, Some("omarchy_asahi_mic"), false);
        assert_eq!(srcs.len(), 2);
        assert_eq!(srcs[0].name, "omarchy_asahi_mic");
        assert!(srcs[0].is_default);
        assert_eq!(srcs[1].name, "effect_output.j316-mic");
        assert!(!srcs[1].is_default);

        let with_mon = parse_pactl_sources(json, Some("omarchy_asahi_mic"), true);
        assert_eq!(with_mon.len(), 3);
    }
}
