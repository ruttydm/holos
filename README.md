<p align="left">
  <img src="assets/holos-logo.svg" alt="Holos" width="320" />
</p>

# Holos

**Unified multi-brand AR/XR glasses daemon, standalone bare-hand gesture engine, and Stark Lab holographic artifact platform for Linux.**

Formerly [`xreal-sense`](https://github.com/ruttydm/holos), **Holos** brings multi-brand AR glasses drivers, standalone/AR camera hand tracking, a native Rune Control Panel, GPU head-tracked 3D parallax, an Omarchy bar widget, and stereoscopic **Holofacts** together into one lightweight, privacy-first Rust + Wayland stack.

---

## Why Holos?

- **Multi-Brand AR/XR Glasses Support (`holos drivers list`):**
  - **XREAL X1 Series** (`1S`, `One`, `One Pro`): zero-root 1,000 Hz IMU + 400 Hz Mag over USB Ethernet (`cdc_ncm`/`cdc_ether` TCP `52998`) + safe allowlisted optics/spatial controls on port `52999`.
  - **XREAL Air Series** (`Air`, `Air 2`, `Air 2 Pro`, `Air 2 Ultra`): USB HID 1,000 Hz IMU + CRC32 MCU brightness, electrochromic dimming, 3D SBS & proximity.
  - **VITURE** (`One`, `One Lite`, `Pro`, `Pro XR`, `Pro 2`, `Luma` series, `Beast` series): USB HID 240 Hz IMU + CRC16 MCU electrochromic film & 3D SBS.
  - **Rokid** (`Air`, `Max`, `Max 2`): USB HID 1,000 Hz IMU + combined proximity & 3D SBS.
  - **RayNeo / TCL** (`Air 2/2s/3/3s/4`, `GT / GT MAX`): USB HID 500 Hz IMU + 3D SBS.
  - **0% CPU when unplugged:** parks silently on Linux `NETLINK_ROUTE` + `NETLINK_KOBJECT_UEVENT` with zero polling loops.
- **Standalone & AR Bare-Hand Gesture Control (`holos hands`):**
  - **Works on a bare laptop with zero glasses connected** — control Hyprland workspaces, volume, brightness, and media right above your keyboard, OR manipulate 3D **Holofacts** and [`parts`](https://github.com/ruttydm/parts) CAD models in Stark Lab spatial mode.
  - **Pure-Rust offline MediaPipe inference:** captures native V4L2 `NV12` (Apple Silicon `apple-isp`) or `YUYV` (ThinkPad/USB UVC) frames and runs Apache-2.0 ONNX Palm Detection + 21-joint Hand Landmark models locally via `tract-onnx` — zero cloud, zero Python, zero C++ OpenCV runtime.
  - **Privacy-first by default:** camera is **OFF by default** (`hands.enabled = false`), auto-throttles to `5 fps` when no hand is visible, and enforces a **Keyboard Guard** bottom exclusion zone + hysteresis pinch clutch so typing never causes false triggers.
- **Standalone & AR Acoustic Triggers (`holos acoustic`):**
  - **Sub-40 ms non-language mouth-sound commands** (double tongue click → Omarchy workspace switch, lip pop → media play/pause, single click → instant 3D/gaze select, soft hiss → continuous clutch) working bare-laptop or alongside AR glasses + hands.
  - **Pure-Rust offline DSP + personal calibration:** 16 kHz mono 10 ms PipeWire capture, radix-2 FFT + gain-invariant MFCCs + adaptive noise floor + keyboard typing & speech guards + local `holos acoustic train <sound>` profile (zero raw audio stored, mic **OFF by default**).
- **One Shared Spatial + Hand + Acoustic Bus (`$XDG_RUNTIME_DIR/holos.sock`, v2):**
  - Streams 6-DOF Madgwick head pose (`quat`, `euler_deg`, `relative_deg`, ZUPT gyro bias) **and** 21-joint One-Euro-filtered `hands` + 12-gesture telemetry over one NDJSON Unix socket, preventing `/dev/video0` conflicts across desktop shortcuts, Holofacts, and `parts`.
  - Preserves a compatibility symlink `$XDG_RUNTIME_DIR/xreal-sense.sock -> holos.sock` and `xreal-sense` / `xreal-panel` / `xreal-parallax` / `xreal` command aliases so existing scripts and keybindings keep working seamlessly.
- **Integrated Desktop Experience:**
  - **`holos-panel`** (`panel/`): native [Rune](https://github.com/anomalyco/rune) Control Panel with live Omarchy theming, multi-brand Glasses controls, a live 21-joint **Hands** page (usable standalone with no glasses), Desktop/Parallax, Profiles, Automation, and live IMU Sensors.
  - **`ruttydm.holos`** (`omarchy/plugins/ruttydm.holos/`): Omarchy bar widget always ready to toggle bare-hand tracking standalone or control connected AR glasses.
  - **`holos-parallax`** (`panel/parallax/`): GPU scene-graph `LayerShellQt` 3D parallax layer (`wallpaper`, `wallpaper_grid`, `void_stars`, `cyber_grid`) with zero software `Canvas` repaints and auto-stop when unplugged.
  - **Holofacts** (`holofacts/` + `skills/holofact/`): single-file 3D & 2.5D stereoscopic holograms with zero-parallax cyan hand ghosts, pinch-drag orbit, two-hand zoom, swipe step navigation, and layered parallax peek (`holofact-view --hands`).
- **Smart Worn Automation:**
  - Motion-based worn detection with asymmetric hysteresis + desk-vibration rejection.
  - **Take-off:** pauses media, restores audio to laptop speakers, releases idle inhibit, turns laptop display back on, and locks session.
  - **Put-on:** Smart Idle Inhibit (`omarchy toggle idle stay-awake`), Audio Follow-Me across all supported AR glasses brands (never hijacking Bluetooth/AirPlay/headphones), and auto laptop-screen-off.

---

## Install & Quick Start

```bash
./scripts/install.sh
```

This builds and installs:
- `~/.local/bin/holos` *(compat symlink: `xreal-sense`)*
- `~/.local/bin/holos-panel` & `~/.local/share/applications/holos-panel.desktop` *(compat: `xreal-panel`)*
- `~/.local/bin/holos-parallax` *(compat: `xreal-parallax`)*
- `~/.local/bin/holos-display` *(compat: `xreal`)*
- `~/.local/bin/holofact-view` & agent `holofact` skill symlinks
- `~/.config/omarchy/plugins/ruttydm.holos/`
- `~/.config/systemd/user/holosd.service` *(cleanly replaces legacy `xreal-sense.service`)*
- `~/.config/holos/config.toml` *(auto-migrated from `~/.config/xreal-sense/` if present)*

### Optional One-Time Setup

1. **Offline Hand-Tracking Models (~8 MB, Apache-2.0):**
   ```bash
   holos hands setup
   ```
   Downloads `palm_detection_mediapipe_2023feb.onnx` and `handpose_estimation_mediapipe_2023feb.onnx` into `~/.local/share/holos/models/` and verifies SHA-256 digests.

2. **Non-Root USB HID Rules (for XREAL Air / VITURE / Rokid / RayNeo):**
   *(Not needed for XREAL 1S / One / One Pro, which stream over USB Ethernet without root.)*
   ```bash
   sudo cp udev/70-holos-glasses.rules /etc/udev/rules.d/
   sudo udevadm control --reload-rules && sudo udevadm trigger
   ```

---

## CLI Usage

```bash
# Status, streaming & driver discovery
holos status --human                    # Glasses, worn state, head pose & hand-tracking summary
holos drivers list                      # All 30 supported models across XREAL, VITURE, Rokid, RayNeo
holos drivers probe                     # Scan currently attached USB Ethernet & HID glasses
holos watch --human                     # Live single-line terminal telemetry dashboard
holos watch --rate 60                   # Stream NDJSON v2 state + events at 60 Hz
holos watch --events-only               # Event-only stream (worn_changed, hands_state_changed, gestures)
holos recenter                          # Zero relative yaw/pitch/roll reference
holos recalibrate                       # Restart online stationary gyro bias estimation

# Standalone & AR Hand Tracking (works even with NO glasses connected!)
holos hands setup                       # Download & verify Apache-2.0 MediaPipe ONNX models (~8 MB)
holos hands devices                     # List V4L2 webcams (e.g. /dev/video0 FaceTime HD Camera)
holos hands on                          # Enable camera hand tracking (Desktop or Spatial mode)
holos hands off                         # Immediately stop camera & release /dev/video0
holos hands toggle                      # Toggle camera hand tracking (bind to a hotkey!)
holos hands mode desktop                # desktop | spatial | passthrough
holos hands status --human              # Live camera FPS, tracked hands & active gesture

# Standalone & AR Acoustic Triggers (works bare-laptop or with glasses!)
holos acoustic devices                  # List PipeWire / PulseAudio microphones
holos acoustic test                     # Live terminal VU meter, noise floor & trigger test
holos acoustic train click              # Personalize sound signatures (~15 s, zero raw audio kept)
holos acoustic train keyboard           # Record negative/reject samples for your exact keyboard
holos acoustic toggle --osd             # Toggle mic listening on/off (ideal for a hotkey!)
holos acoustic mode desktop             # desktop | spatial | passthrough
holos acoustic status --human           # Live mic state, adaptive noise floor & last trigger

# Safe Hardware Controls (auto-routed to XREAL X1 TCP 52999 or USB HID brand driver)
holos glasses status --human
holos glasses set brightness 7          # 0..9
holos glasses step brightness up --osd  # up | down | min | max (with Omarchy OSD)
holos glasses set dimmer theater        # clear | shade | theater
holos glasses set color-temp 4          # 0..8 (0=Warmer, 4=Standard, 8=Cooler)
holos glasses set size 110              # virtual screen size, 80..130 % (X1)
holos glasses set distance 3.5          # virtual screen distance, 1..10 m (X1)
holos glasses set ultrawide on          # on | off (21:9 virtual monitor)
holos glasses set stabilizer on         # on | off
holos glasses set mode-3d off           # on | off (2D / 3D Full-SBS)
holos glasses set auto-shutdown 10m     # 30s | 5m | 10m | 20m | 1h | never
holos glasses set proximity-sleep on    # on | off
holos glasses recenter                  # Recenter spatial view + host pose

# Named Profiles (~/.config/holos/profiles.toml)
holos profile list
holos profile save "Stark Lab" --description "Clear lenses + Cyber Horizon + Spatial hands"
holos profile apply stark-lab
holos profile delete stark-lab

# Live Config (saves atomically & hot-reloads holosd.service)
holos config get --json
holos config set worn.preset reclined   # strict | normal | reclined
holos config set parallax.enabled true
holos config set parallax.style void_stars
holos config set hands.keyboard_guard_y 0.88
holos config set hands.desktop_bindings.wrist_dial auto

# Launch UI & Stereoscopic Holofacts
holos-panel                             # Opens Holos Control Panel
holos-panel --tab hands                 # glasses | hands | desktop | profiles | automation | sensors
holos view my-holofact.html --hands     # Pop out a 3D Holofact with live head + bare-hand controls
```

---

## Unix Socket API (`$XDG_RUNTIME_DIR/holos.sock`, v2)

Newline-delimited JSON, bidirectional, fully backwards-compatible with v1 clients (compatibility symlink at `$XDG_RUNTIME_DIR/xreal-sense.sock`):

- **Server → Client:**
  - `"type": "state"` (`v: 2`): `connected`, `device` (includes `brand`, `transport`, `capabilities`), `worn`, `pose`, and `hands` (`enabled`, `active`, `mode`, `source`, `fps`, `sleeping`, `models_ready`, `hands: [TrackedHand]` with 21 `[x, y, z]` landmarks, `gesture: { kind, active, delta, roll_delta_deg, cursor, dwell_progress }`).
  - `"type": "event"`: `connected`, `disconnected`, `worn_changed`, `hands_state_changed`, `gesture_triggered`, `recentered`, `recalibrated`, `config_reloaded`, `actions_executed`.
- **Client → Server:**
  - `{"cmd":"status"}`
  - `{"cmd":"subscribe","rate_hz":60,"events_only":false,"topics":["pose","hands"]}`
  - `{"cmd":"hands_set","enabled":true,"mode":"spatial"}`
  - `{"cmd":"inject_hands","frame":{"hands":[...]}}` *(external tracker / automated test injection)*
  - `{"cmd":"recenter"}` / `{"cmd":"recalibrate"}` / `{"cmd":"reload_config"}`

---

## Hardware Verification & Safety Notes

### Verified on Hardware (`XREAL 1S 3318:043e`, fw `1.9.1.20260914175625`, MacBook Pro M1 Asahi Linux)
- **X1 Port `52998` IMU Stream:** verified `5,599` frames in `4.00 s` (`1,000 Hz` IMU + `400 Hz` Mag, `0` dropped bytes), RDF → Head Frame (`+X=Right, +Y=Up, +Z=Back`), and a **~34× separation** in 50 ms bucket-averaged gyro RMS between resting (`0.00035–0.00085 rad/s`) and calmly worn (`0.007–0.017 rad/s`).
- **X1 Port `52999` Safe Hardware Allowlist:** strictly allows only display, optics, screen size/distance, spatial mode, sleep, and recenter writes. Firmware flashing, reboot, shutdown, storage wipe, and audio protocol switching are permanently excluded.
- **USB HID Multi-Brand Drivers (`XREAL Air`, `VITURE`, `Rokid`, `RayNeo`):** implemented from documented open-source community packet formats (`xrealAirLinuxDriver`, `viture-sdk`, `BreezyDesktop`, `XRDriver`) and covered by synthetic packet & CRC unit tests; live physical testing on non-X1 headsets is pending hardware availability.
- **Apple Silicon Camera & MediaPipe ONNX:** `/dev/video0` (`apple-isp` `NV12`) enumeration and pure-Rust `tract-onnx` inference on both OpenCV Zoo MediaPipe hand models are verified live on `aarch64`.

---

## Documentation

- [`config/example.toml`](config/example.toml) — complete documented configuration reference
- [`docs/ACOUSTIC_TRIGGERS.md`](docs/ACOUSTIC_TRIGGERS.md) — Holos Acoustic Triggers DSP, calibration & Stark Lab combos
- [`holofacts/README.md`](holofacts/README.md) — Holofacts 3D/2.5D stereoscopic viewer & bare-hand controls
- [`docs/VISION.md`](docs/VISION.md) — spatial computing & Stark Lab roadmap
- [`docs/RESEARCH_AND_IDEAS.md`](docs/RESEARCH_AND_IDEAS.md) — protocol reverse engineering & sensor synergies
- [`docs/HOLOFACTS.md`](docs/HOLOFACTS.md) — Holofacts architecture & authoring spec
