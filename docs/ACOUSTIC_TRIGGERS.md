# Holos Acoustic Triggers

> **Low-latency, privacy-first, non-language vocal & mouth-sound commands** built into the unified **Holos** daemon — working **standalone on a bare laptop** (zero AR glasses needed) and alongside **AR glasses + bare-hand tracking** over `$XDG_RUNTIME_DIR/holos.sock`.

---

## 1. Design Philosophy: Companion Controls, Not a Mouse Replacement

Full speech-to-text (Whisper / Superwhisper / Monologue) adds ~300–1000 ms of latency and feels awkward in quiet spaces. Non-language mouth sounds (inspired by Talon / Parrot.py) give fast, language-free triggers meant to **complement** your mouse and keyboard — especially when leaning back, drinking coffee, or wearing AR glasses without your hands on the desk:

| Sound | Physical Cue | DSP Classification Latency | Default Desktop Action | Spatial Mode (`holos.sock` ready) |
| --- | --- | --- | --- | --- |
| **Double Tongue Click** (`double_click`) | Crisp `"tck-tck"` (`70–450 ms` apart, spectrally matched) | ~25–35 ms from 2nd click | **Next workspace** (`hyprctl dispatch 'hl.dsp.focus({ workspace = "m+1" })'`, with automatic classic Hyprland fallback; **Former** / **Previous** selectable in Rune) | Toggle / reset view |
| **Lip Pop** (`pop`) | Bilabial `"pop"` (`450–1800 Hz` resonance) | ~30–40 ms | **Pause media** (`omarchy-shell -q media pause` — pause-only by default so accidental triggers can't start loud audio; `playPause` / `scratchpad` selectable in panel) | Undo / step back |
| **Single Tongue Click** (`click`) | Crisp `"tck"` (`1.8–6 kHz` impulse) | ~25–35 ms | **Unbound by default** *(mouse & keyboard stay primary; reduces accidental triggers)* | Proposed reticle/hand-target confirm |
| **Soft Hiss Hold** (`hiss`) | Sustained `"tss"` / `"shh"` (`≥ 80 ms`) | ~80 ms onset | **Unbound by default** *(optional hold actions in `config.toml`)* | Proposed continuous clutch (orbit/pan) |
| **Whistle Hold** (`whistle`) | Sustained pure tone (`≥ 100 ms`) | ~100 ms onset | **Unbound by default** | Optional continuous scrub |
| **Custom Trained Sounds** | Any personal sound (`snap`, etc.) | ~30–40 ms | Bind under `[acoustic.desktop_bindings.custom]` | Streamed directly over `holos.sock` |

*(Note: reported DSP latencies measure internal frame onset-to-classification; physical end-to-end latency additionally includes PipeWire capture quantum and Hyprland/shell command execution.)*

---

## 2. Privacy & Capture Lifecycle

- **Microphone OFF by default (`acoustic.enabled = false`):** zero audio capture, zero CPU, mic indicator stays off until explicitly enabled (`holos acoustic on` / `toggle`, `holos-panel`, or `ruttydm.holos` bar widget).
- **Verified shutdown:** turning acoustic triggers off immediately interrupts subprocess backends, joins the capture worker thread (closing the PipeWire stream), and releases any active desktop hold action cleanly.
- **Zero raw audio stored or transmitted:** all DSP runs purely in-memory in Rust (`16 kHz` mono `f32`, `10 ms` hops). Personal calibration (`~/.local/share/holos/acoustic/profile.json`, owner-only `0600`) stores **only 24-dimensional spectral/envelope feature vectors** — never WAV/PCM recordings.
- **Zero extra crate dependencies:** dynamic `libpulse-simple.so.0` (`PipeWire-Pulse` direct, `fragsize = 640` bytes = 10 ms) with verified `pw-record` / `parecord` / `arecord` subprocess fallback.

---

## 3. False-Positive Guardrails (and Real-World Calibration)

1. **Adaptive Noise Floor (`NoiseFloor`):** tracks steady room/fan/HVAC noise smoothly, freezes during short clicks, and automatically recovers if ambient noise jumps permanently (e.g., laptop fans spinning up).
2. **Keyboard Typing Guard (`acoustic.typing_guard = true`):** rejects laptop-chassis low-frequency thuds (`< 500 Hz` thock) and rapid multi-impulse typing bursts (`≥ 3` impulses within `650 ms`), plus checks spectral self-consistency between the two clicks of a `double_click`.
3. **Speech & Cough Guard (`acoustic.speech_guard = true`):** suppresses trailing plosives briefly after long (> 95 ms) unclassified speech/cough bursts and pauses hold onset while active.
4. **Negative-Class Personal Calibration (`holos acoustic train keyboard` or in Rune → Acoustic → Calibration):** record 10–12 samples of your exact laptop switches, trackpad clicks, or desk taps as an explicit reject class — compared independently with k-NN + margin rejection against your positive classes.

*(Real-world laptop acoustics vary by room, speakers, and desk — open the **Acoustic** tab in Rune (`holos-panel --tab acoustic`) to calibrate **Tongue click**, **Lip pop**, **Keyboard noise (reject)**, and **Soft hiss** directly in-app with live VU feedback and per-sound consistency scores.)*

---

## 4. Personal Calibration & CLI Quick Reference

```bash
# List PipeWire / PulseAudio capture microphones
holos acoustic devices

# Safe recognition-only live VU meter & trigger test (works even with daemon mic OFF!)
holos acoustic test --local

# Personalize to your exact mic (omarchy_asahi_mic, AirPods, USB mic, or glasses mic)
holos acoustic train click              # 12 samples (~15 s), zero raw audio saved
holos acoustic train pop
holos acoustic train hiss --sustained
holos acoustic train keyboard           # negative/reject class for your exact switches!
holos acoustic profile list             # inspect consistency scores & trained classes

# Toggle & control daemon listening (bind toggle to a Hyprland hotkey!)
holos acoustic toggle --osd
holos acoustic on --mode desktop --osd
holos acoustic mode spatial             # switch to Spatial stream mode (desktop bindings off)
holos acoustic off --osd
holos acoustic status --human

# Quick preset changes (also editable in `holos-panel --tab acoustic`)
holos config set acoustic.preset.double_click former   # next | former | prev | off
holos config set acoustic.preset.pop pause             # pause | play_pause | scratchpad | off
```

---

## 5. Stark Lab Multimodal Bus (`holos.sock` v2)

Head pose, 21-joint bare hands, and acoustic triggers share one unified NDJSON Unix socket (`$XDG_RUNTIME_DIR/holos.sock`, relayed over `/ws/pose` by `holofact-view` with desktop shell command strings scrubbed):

- **IPC v2 State (`state.acoustic`):** `enabled`, `active`, `mode`, `source`, `listening`, `noise_floor_db`, `level_db`, `profile_sounds`, `last_trigger` (`sound`, `confidence`, `latency_ms`, `ts_ms`), `active_hold`, `hold_duration_ms`, `suppressed_reason`, `error`.
- **IPC Events (`type: "event"`):** `"acoustic_triggered"` and `"acoustic_state_changed"`.
- **IPC Commands:**
  - `{"cmd":"acoustic_set","enabled":true,"mode":"spatial","persisted":false}`
  - `{"cmd":"inject_acoustic","event":{"sound":"double_click","confidence":0.95,"execute_actions":false}}` *(simulation-only by default)*
- **Proposed Spatial Integrations (Holofacts & `parts` CAD):**
  - **Hand Point / Head-Reticle + Tongue Click (`click`):** confirm the highlighted 3D target without waiting 500 ms for radial dwell (once a spatial client opts into active targeting).
  - **Soft Hiss Clutch (`hiss_start` → `hiss_end`):** continuous orbit/pan clutch without cramping a pinch gesture.
