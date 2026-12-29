//! The panel's state, and everything that can be done to it.
//!
//! A change shows at once, goes out as a [`Command`], and is then replaced by what the source
//! itself says. If it failed, that puts the control back.

use std::time::{Duration, Instant};

use rune::{LiveRegion, TextEdit, Tx};

use crate::model::{
    Acoustic, Config, DeviceCapabilities, Display, FirmwareCheck, FirmwarePreflight,
    FirmwareStatus, FirmwareVerify, Glasses, Hands, Live, Mode, Profiles, Sensitivity,
    human_sound_name, on_off,
};
use crate::system::{
    Answer, Command, DISPLAY, FirmwareJob, FirmwareReply, First, GLIDE, HIDDEN_HZ, HOLOS,
    MOVING_HZ, QUIET_HZ, REPLUG, Source, System, TERMINAL_LAUNCH,
};
use crate::theme::{Look, Palette};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Glasses,
    Hands,
    Acoustic,
    Desktop,
    Profiles,
    Automation,
    Sensors,
}

impl Tab {
    pub const ALL: [Self; 7] =
        [Self::Glasses, Self::Hands, Self::Acoustic, Self::Desktop, Self::Profiles, Self::Automation, Self::Sensors];

    pub fn name(self) -> &'static str {
        match self {
            Self::Glasses => "Glasses",
            Self::Hands => "Hands",
            Self::Acoustic => "Acoustic",
            Self::Desktop => "Desktop",
            Self::Profiles => "Profiles",
            Self::Automation => "Automation",
            Self::Sensors => "Sensors",
        }
    }

    /// `--tab`, with the names the Qt panel had.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "glasses" | "optics" => Self::Glasses,
            "hands" | "gestures" | "camera" => Self::Hands,
            "acoustic" | "sound" | "sounds" | "mic" | "voice" => Self::Acoustic,
            "desktop" | "display" | "parallax" => Self::Desktop,
            "profiles" | "profile" => Self::Profiles,
            "sense" | "automation" => Self::Automation,
            "sensors" | "telemetry" | "info" => Self::Sensors,
            _ => return None,
        })
    }
}

pub struct Toast {
    pub text: String,
    pub error: bool,
    until: f64,
}

/// What was last asked of the camera or microphone. It shows until the daemon says the same,
/// but not for longer than [`Asked::PATIENCE`]: whether a privacy sensor is on must not be wishful.
#[derive(Default)]
struct Asked {
    camera: Option<bool>,
    mode: Option<Mode>,
    mic: Option<bool>,
    acoustic_mode: Option<Mode>,
    since: Option<Instant>,
}

impl Asked {
    const PATIENCE: Duration = Duration::from_secs(2);

    fn settle(&mut self, told_hands: Option<&Hands>, told_acoustic: Option<&Acoustic>) {
        if self.since.is_some_and(|since| since.elapsed() > Self::PATIENCE) {
            *self = Self::default();
        }
        if let Some(told) = told_hands {
            self.camera = self.camera.filter(|on| *on != told.enabled);
            self.mode = self.mode.filter(|mode| mode.id() != told.mode);
        }
        if let Some(told) = told_acoustic {
            self.mic = self.mic.filter(|on| *on != told.enabled);
            self.acoustic_mode = self.acoustic_mode.filter(|mode| mode.id() != told.mode);
        }
    }
}

/// Where commands go.
pub enum Out {
    System(System),
    /// Scenes and tests change nothing.
    Kept(Vec<Command>),
}

pub struct State {
    pub tab: Tab,
    pub look: Look,
    pub glasses: Option<Glasses>,
    pub display: Option<Display>,
    pub config: Option<Config>,
    pub profiles: Option<Profiles>,
    /// `None` while the daemon doesn't answer.
    pub live: Option<Live>,
    /// Mode changes that the glasses are still busy with.
    pub replugging: u32,
    pub toast: Option<Toast>,
    pub name: TextEdit,
    pub note: TextEdit,
    /// The profile whose deletion waits for a second click.
    pub deleting: Option<String>,
    /// The models that find hands in a picture are being fetched.
    pub downloading: bool,
    /// Guided official-OTA firmware state (strictly read-only + orchestrated handoff).
    pub fw_status: Option<FirmwareStatus>,
    pub fw_check: Option<FirmwareCheck>,
    pub fw_preflight: Option<FirmwarePreflight>,
    pub fw_verify: Option<FirmwareVerify>,
    pub fw_open: bool,
    pub fw_busy: Option<&'static str>,
    pub fw_error: Option<String>,
    pub fw_ack_risk: bool,
    pub fw_show_builds: bool,
    pub fw_audio_ok: Option<bool>,
    pub out: Out,
    asked: Asked,
    hidden: bool,
}

impl State {
    pub fn new(first: First, out: Out, tab: Tab) -> Self {
        let mut s = Self {
            tab,
            look: Look::new(first.palette.unwrap_or_default()),
            glasses: None,
            display: None,
            config: None,
            profiles: None,
            // Said to be missing only once the socket has been tried.
            live: Some(Live::default()),
            replugging: 0,
            toast: None,
            name: TextEdit::new(""),
            note: TextEdit::new(""),
            deleting: None,
            downloading: false,
            fw_status: None,
            fw_check: None,
            fw_preflight: None,
            fw_verify: None,
            fw_open: false,
            fw_busy: None,
            fw_error: None,
            fw_ack_risk: false,
            fw_show_builds: false,
            fw_audio_ok: None,
            out,
            asked: Asked::default(),
            hidden: false,
        };
        for answer in first.answers {
            s.learn(answer);
        }
        s
    }

    // What comes in. Each says whether it changed anything that shows.

    pub fn learn(&mut self, answer: Answer) -> bool {
        fn put<T: PartialEq>(slot: &mut Option<T>, new: T) -> bool {
            let changed = slot.as_ref() != Some(&new);
            *slot = Some(new);
            changed
        }
        match answer {
            Answer::Glasses(g) => put(&mut self.glasses, g),
            Answer::Display(d) => put(&mut self.display, d),
            Answer::Config(c) => put(&mut self.config, c),
            Answer::Profiles(p) => put(&mut self.profiles, p),
            Answer::Firmware(f) => {
                let changed = put(&mut self.fw_status, f);
                if self.in_maintenance() {
                    self.fw_open = true;
                }
                changed
            }
        }
    }

    pub fn hear(&mut self, live: Option<Live>) -> bool {
        /// What shows on every page: the light in the sidebar, and what the glasses can do.
        fn shown(live: &Option<Live>) -> impl PartialEq + '_ {
            live.as_ref().map(|l| {
                let device = l.device.as_ref().map(|d| (&d.product, &d.brand, &d.transport, &d.capabilities));
                let hands = l.hands.as_ref().map(|h| (h.enabled, &h.mode, h.active, h.sleeping, h.error.is_some()));
                let acoustic = l.acoustic.as_ref().map(|a| {
                    (
                        a.enabled,
                        &a.mode,
                        a.active,
                        a.error.is_some(),
                        a.calibration.as_ref().map(|c| (&c.sound, &c.stage, c.collected)),
                    )
                });
                let maint = l.maintenance.as_ref().map(|m| (m.active, &m.phase, &m.session_id));
                (l.connected, &l.worn.state, device, hands, acoustic, maint)
            })
        }
        let before = (
            self.camera_on(),
            self.hands_mode(),
            self.mic_on(),
            self.acoustic_mode(),
            self.in_maintenance(),
        );
        let changed = match self.tab {
            Tab::Sensors | Tab::Hands | Tab::Acoustic => self.live != live,
            _ => shown(&self.live) != shown(&live),
        };
        if live.is_none() {
            self.asked = Asked::default();
        }
        self.live = live;
        if self.in_maintenance() {
            self.fw_open = true;
        }
        self.asked.settle(
            self.live.as_ref().and_then(|l| l.hands.as_ref()),
            self.live.as_ref().and_then(|l| l.acoustic.as_ref()),
        );
        let after = (
            self.camera_on(),
            self.hands_mode(),
            self.mic_on(),
            self.acoustic_mode(),
            self.in_maintenance(),
        );
        (changed || before != after) && !self.hidden
    }

    pub fn set_palette(&mut self, palette: Palette, tx: &mut Tx) -> bool {
        let changed = self.look.palette != palette;
        if changed {
            self.look = Look::new(palette);
            tx.color_motion(rune::tok::motion::CALM);
        }
        changed
    }

    /// A command failed. What it was to change is as it was.
    pub fn failed(&mut self, why: String, tx: &mut Tx) -> bool {
        self.asked = Asked::default();
        self.say(why, true, tx)
    }

    pub fn say(&mut self, text: String, error: bool, tx: &mut Tx) -> bool {
        tx.announce(text.clone(), if error { LiveRegion::Assertive } else { LiveRegion::Polite });
        self.show_toast(text, error);
        if let Some(t) = &mut self.toast {
            t.until = tx.clock() + if error { 6.0 } else { 2.6 };
            tx.wake_at(t.until);
        }
        true
    }
    pub fn show_toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast { text: text.into(), error, until: f64::INFINITY });
    }

    pub fn tick(&mut self, tx: &mut Tx) -> bool {
        let over = self.toast.as_ref().is_some_and(|t| tx.clock() >= t.until);
        if over {
            self.toast = None;
        }
        // An offline or stopped camera may never send another frame.
        if let Some(since) = self.asked.since {
            if self.asked.camera.is_none() && self.asked.mode.is_none() {
                self.asked.since = None;
            } else if let Some(left) = Asked::PATIENCE.checked_sub(since.elapsed()) {
                tx.wake_at(tx.clock() + left.as_secs_f64());
            } else {
                self.asked = Asked::default();
                return true;
            }
        }
        over
    }

    /// From here on changes are real. What the first read missed is asked for again.
    pub fn connect(&mut self, system: System) {
        let missing = [
            (self.glasses.is_none(), Source::Glasses),
            (self.display.is_none(), Source::Display),
            (self.config.is_none(), Source::Config),
            (self.profiles.is_none(), Source::Profiles),
            (self.fw_status.is_none(), Source::Firmware),
        ];
        system.read(&missing.into_iter().filter(|(is, _)| *is).map(|(_, source)| source).collect::<Vec<_>>());
        // Pressed before the first frame was through: hardly possible, but then it counts.
        if let Out::Kept(early) = std::mem::replace(&mut self.out, Out::System(system.clone())) {
            for command in early {
                system.run(command);
            }
        }
        self.pace();
    }

    pub fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
        self.pace();
    }

    fn pace(&self) {
        if let Out::System(system) = &self.out {
            system.set_rate(match (self.hidden, self.tab) {
                (true, _) => HIDDEN_HZ,
                (false, Tab::Sensors | Tab::Hands | Tab::Acoustic) => MOVING_HZ,
                _ => QUIET_HZ,
            });
        }
    }

    // What to know.

    pub fn in_maintenance(&self) -> bool {
        self.live.as_ref().and_then(|l| l.maintenance.as_ref()).is_some_and(|m| m.active)
            || self.fw_status.as_ref().and_then(|f| f.maintenance.as_ref()).is_some_and(|m| m.active)
    }
    pub fn maintenance_phase(&self) -> Option<&str> {
        self.fw_status
            .as_ref()
            .and_then(|f| f.session.as_ref().map(|s| s.phase.as_str()))
            .or_else(|| self.fw_status.as_ref().and_then(|f| f.maintenance.as_ref().map(|m| m.phase.as_str())))
            .or_else(|| self.live.as_ref().and_then(|l| l.maintenance.as_ref().map(|m| m.phase.as_str())))
    }
    pub fn active_fw_session_id(&self) -> Option<String> {
        self.fw_status
            .as_ref()
            .and_then(|f| f.session.as_ref().map(|s| s.session_id.clone()))
            .or_else(|| self.fw_status.as_ref().and_then(|f| f.maintenance.as_ref().and_then(|m| m.session_id.clone())))
            .or_else(|| self.live.as_ref().and_then(|l| l.maintenance.as_ref().and_then(|m| m.session_id.clone())))
    }
    pub fn plugged_in(&self) -> bool {
        self.glasses.as_ref().is_some_and(|g| g.connected)
    }
    pub fn control_allowed(&self) -> bool {
        self.flag("glasses_control.enabled") != Some(false)
    }
    /// Whether the settings in the glasses can be changed now.
    pub fn in_reach(&self) -> bool {
        !self.in_maintenance() && self.plugged_in() && self.control_allowed()
    }
    /// Whether there are glasses at all, even if their settings can't be read.
    pub fn has_glasses(&self) -> bool {
        self.plugged_in() || self.live.as_ref().is_some_and(|l| l.connected)
    }
    /// What the glasses can do: everything, unless the daemon knows better.
    pub fn can(&self) -> DeviceCapabilities {
        let device = self.live.as_ref().filter(|l| l.connected).and_then(|l| l.device.as_ref());
        device.and_then(|d| d.capabilities).unwrap_or_default()
    }
    pub fn hands(&self) -> Option<&Hands> {
        self.live.as_ref()?.hands.as_ref()
    }
    /// Whether the camera looks for hands. The daemon knows; the config is what it starts with.
    pub fn camera_on(&self) -> Option<bool> {
        self.asked.camera.or_else(|| self.hands().map(|h| h.enabled)).or_else(|| self.flag("hands.enabled"))
    }
    pub fn hands_mode(&self) -> Option<Mode> {
        let told = || self.hands().and_then(|h| Mode::named(&h.mode));
        let saved = || self.config.as_ref()?.text("hands.mode").and_then(Mode::named);
        self.asked.mode.or_else(told).or_else(saved)
    }
    pub fn acoustic(&self) -> Option<&Acoustic> {
        self.live.as_ref()?.acoustic.as_ref()
    }
    pub fn mic_on(&self) -> Option<bool> {
        self.asked.mic.or_else(|| self.acoustic().map(|a| a.enabled)).or_else(|| self.flag("acoustic.enabled"))
    }
    pub fn acoustic_mode(&self) -> Option<Mode> {
        let told = || self.acoustic().and_then(|a| Mode::named(&a.mode));
        let saved = || self.config.as_ref()?.text("acoustic.mode").and_then(Mode::named);
        self.asked.acoustic_mode.or_else(told).or_else(saved)
    }
    pub fn flag(&self, key: &str) -> Option<bool> {
        self.config.as_ref()?.flag(key)
    }
    pub fn number(&self, key: &str) -> Option<f64> {
        self.config.as_ref()?.number(key)
    }

    // What to do.

    fn run(&mut self, command: Command) {
        let replugs = command.replugs();
        let added = match &mut self.out {
            Out::System(system) => system.run(command),
            Out::Kept(kept) => {
                kept.push(command);
                true
            }
        };
        if replugs && added {
            self.replugging += 1;
        }
    }

    pub fn show(&mut self, tab: Tab) {
        self.tab = tab;
        self.deleting = None;
        self.pace();
    }

    pub fn refresh(&mut self) {
        if let Out::System(system) = &self.out {
            system.read(&Source::ALL);
        }
    }

    fn set_glasses(&mut self, setting: &str, value: &str, assume: impl FnOnce(&mut Glasses)) {
        if let Some(g) = &mut self.glasses {
            assume(g);
        }
        let args = ["glasses", "set", setting, value];
        self.run(Command::new(HOLOS, &args, &[Source::Glasses]).sets());
    }
    /// The same for a setting that makes the glasses reconnect as another display.
    fn set_mode(&mut self, setting: &str, value: &str, assume: impl FnOnce(&mut Glasses)) {
        if let Some(g) = &mut self.glasses {
            assume(g);
        }
        let args = ["glasses", "set", setting, value];
        self.run(Command::new(HOLOS, &args, &Source::ALL).sets().settles(REPLUG));
    }

    pub fn set_brightness(&mut self, level: u32) {
        if self.glasses.as_ref().is_some_and(|g| g.brightness != Some(level)) {
            self.set_glasses("brightness", &level.to_string(), |g| g.brightness = Some(level));
        }
    }
    pub fn set_color_temp(&mut self, level: u32) {
        if self.glasses.as_ref().is_some_and(|g| g.color_temp != Some(level)) {
            self.set_glasses("color-temp", &level.to_string(), |g| g.color_temp = Some(level));
        }
    }
    /// While `done` is false a hand is still moving it, and only the panel follows.
    pub fn set_screen_size(&mut self, pct: u32, done: bool) {
        if let Some(g) = &mut self.glasses {
            let per_pct = g.screen_diagonal_in.zip(g.screen_size_pct).map(|(i, p)| i as f32 / p.max(1) as f32);
            g.screen_diagonal_in = per_pct.map(|i| (i * pct as f32).round() as u32);
            g.screen_size_pct = Some(pct);
        }
        if done {
            self.move_screen("size", &pct.to_string());
        }
    }
    pub fn set_screen_distance(&mut self, m: f64, done: bool) {
        if let Some(g) = &mut self.glasses {
            // How large that looks is for the glasses to say.
            g.screen_diagonal_in = None;
            g.screen_distance_m = Some(m);
        }
        if done {
            self.move_screen("distance", &format!("{m:.1}"));
        }
    }
    fn move_screen(&mut self, setting: &str, value: &str) {
        let args = ["glasses", "set", setting, value];
        self.run(Command::new(HOLOS, &args, &[Source::Glasses]).sets().settles(GLIDE));
    }
    pub fn set_dimmer(&mut self, mode: &str) {
        self.set_glasses("dimmer", mode, |g| g.dimmer = Some(mode.into()));
    }
    pub fn set_stabilizer(&mut self, on: bool) {
        self.set_glasses("stabilizer", on_off(on), |g| g.stabilizer = Some(on));
    }
    pub fn set_auto_shutdown(&mut self, after: &str) {
        self.set_glasses("auto-shutdown", after, |g| g.auto_shutdown = Some(after.into()));
    }
    pub fn set_proximity_sleep(&mut self, on: bool) {
        self.set_glasses("proximity-sleep", on_off(on), |g| g.proximity_sleep = Some(on));
    }
    pub fn set_ultrawide(&mut self, on: bool) {
        self.set_mode("ultrawide", on_off(on), |g| g.ultrawide = Some(on));
    }
    pub fn set_3d(&mut self, on: bool) {
        self.set_mode("mode-3d", on_off(on), |g| g.mode_3d = Some(on));
    }

    pub fn recenter(&mut self) {
        let args: &[&str] =
            if self.in_reach() && self.can().recenter { &["glasses", "recenter"] } else { &["recenter"] };
        self.run(Command::new(HOLOS, args, &[]).done("Recentered"));
    }
    pub fn recalibrate(&mut self) {
        let command = Command::new(HOLOS, &["recalibrate"], &[]);
        self.run(command.done("Calibrating. Keep the glasses still for a moment."));
    }

    pub fn set_flag(&mut self, key: &str, on: bool) {
        self.set_config(key, if on { "true" } else { "false" }, on);
    }
    pub fn set_number(&mut self, key: &str, value: f64) {
        self.set_config(key, &value.to_string(), value);
    }
    /// A number on a scale. Each change is written to the daemon's config, so only the last of a
    /// drag is.
    fn slide(&mut self, key: &str, value: f64, done: bool) {
        if let Some(c) = &mut self.config {
            c.assume(key, value);
        }
        if done {
            self.set_number(key, value);
        }
    }
    /// Parallax depth.
    pub fn set_strength(&mut self, value: f32, done: bool) {
        self.slide("parallax.strength", (value as f64 * 10.0).round() / 10.0, done);
    }
    /// How far down the picture hands count. Below it they are typing.
    pub fn set_guard(&mut self, y: f32, done: bool) {
        self.slide("hands.keyboard_guard_y", hundredths(y), done);
    }
    /// How close thumb and finger must come, in widths of the palm.
    pub fn set_pinch(&mut self, ratio: f32, done: bool) {
        self.slide("hands.pinch_engage_ratio", hundredths(ratio), done);
    }
    pub fn set_text(&mut self, key: &str, value: &str) {
        self.set_config(key, value, value);
    }
    fn set_config(&mut self, key: &str, value: &str, assumed: impl Into<serde_json::Value>) {
        if let Some(c) = &mut self.config {
            c.assume(key, assumed);
        }
        self.run(Command::new(HOLOS, &["config", "set", key, value], &[Source::Config]).sets());
    }

    /// Persist panel changes and also apply them to the running daemon.
    pub fn set_camera(&mut self, on: bool) {
        if let Some(c) = &mut self.config {
            c.assume("hands.enabled", on);
        }
        self.asked.camera = Some(on);
        self.asked.since = Some(Instant::now());
        self.run(Command::new(HOLOS, &["hands", on_off(on), "--save"], &[Source::Config]));
    }
    pub fn set_hands_mode(&mut self, mode: Mode) {
        if let Some(c) = &mut self.config {
            c.assume("hands.mode", mode.id());
        }
        self.asked.mode = Some(mode);
        self.asked.since = Some(Instant::now());
        self.run(Command::new(HOLOS, &["hands", "mode", mode.id(), "--save"], &[Source::Config]));
    }
    pub fn set_mic(&mut self, on: bool) {
        if let Some(c) = &mut self.config {
            c.assume("acoustic.enabled", on);
        }
        self.asked.mic = Some(on);
        self.asked.since = Some(Instant::now());
        self.run(Command::new(HOLOS, &["acoustic", on_off(on), "--save"], &[Source::Config]));
    }
    pub fn set_acoustic_mode(&mut self, mode: Mode) {
        if let Some(c) = &mut self.config {
            c.assume("acoustic.mode", mode.id());
        }
        self.asked.acoustic_mode = Some(mode);
        self.asked.since = Some(Instant::now());
        self.run(Command::new(HOLOS, &["acoustic", "mode", mode.id(), "--save"], &[Source::Config]));
    }
    /// Minimum dB above the adaptive noise floor before a sound opens the VAD gate.
    pub fn set_vad_snr(&mut self, db: f32, done: bool) {
        self.slide("acoustic.vad_snr_db", (db as f64 * 2.0).round() / 2.0, done);
    }
    /// Maximum gap (ms) between two tongue clicks to fire `double_click`.
    pub fn set_double_click_gap(&mut self, ms: f32, done: bool) {
        self.slide("acoustic.double_click_window_ms", ((ms / 10.0).round() * 10.0) as f64, done);
    }
    pub fn launch_acoustic_test(&mut self) {
        self.run(Command::new(TERMINAL_LAUNCH, &["holos acoustic test --local"], &[]).detached());
    }
    pub fn start_calibration(&mut self, sound: &str) {
        self.run(Command::new(HOLOS, &["acoustic", "calibrate", "start", sound], &[]));
    }
    pub fn cancel_calibration(&mut self) {
        self.run(Command::new(HOLOS, &["acoustic", "calibrate", "cancel"], &[]));
    }
    pub fn clear_calibration(&mut self, sound: &str) {
        let done = format!("Cleared {}", human_sound_name(sound));
        self.run(Command::new(HOLOS, &["acoustic", "profile", "delete", sound], &[]).done(done));
    }
    pub fn fetch_models(&mut self) {
        if !self.downloading {
            self.downloading = true;
            self.run(Command::new(HOLOS, &["hands", "setup"], &[]).aside());
        }
    }
    /// `holos hands setup` already asks the daemon to reload. A second toggle here
    /// would override a runtime choice made while the download was in flight.
    pub fn models_came(&mut self, result: Result<(), String>, tx: &mut Tx) -> bool {
        self.downloading = false;
        if let Err(why) = result {
            return self.say(why, true, tx);
        }
        self.say("Hand models installed".into(), false, tx)
    }

    pub fn set_sensitivity(&mut self, to: Sensitivity) {
        if let Some(c) = &mut self.config {
            c.assume("worn.still_gyro_rms", to.still_gyro_rms());
            if to == Sensitivity::Reclined {
                c.assume("worn.off_delay_secs", 8.0);
            }
        }
        let args = ["config", "set", "worn.preset", to.id()];
        self.run(Command::new(HOLOS, &args, &[Source::Config]).sets());
    }

    fn set_display(&mut self, args: &[&str], assume: impl FnOnce(&mut Display)) {
        if let Some(d) = &mut self.display {
            assume(d);
        }
        self.run(Command::new(DISPLAY, args, &[Source::Display]).sets());
    }
    pub fn set_laptop_screen(&mut self, on: bool) {
        self.set_display(&["laptop", on_off(on)], |d| d.laptop = Some(on_off(on).into()));
    }
    pub fn set_mirror(&mut self, on: bool) {
        self.set_display(&["mirror", on_off(on)], |d| d.mirror = Some(on_off(on).into()));
    }
    pub fn set_glasses_only(&mut self, on: bool) {
        self.set_display(&["auto", on_off(on)], |d| d.auto = Some(on_off(on).into()));
    }
    pub fn set_scale(&mut self, scale: &str) {
        self.set_display(&["scale", scale], |d| d.scale = scale.parse().ok());
    }
    pub fn set_rate(&mut self, rate: &str) {
        self.set_display(&["rate", rate], |d| d.rate_pref = Some(rate.into()));
    }

    pub fn apply_profile(&mut self, id: &str) {
        let Some(p) = &mut self.profiles else { return };
        p.active = Some(id.into());
        let done = format!("{} applied", p.name(id));
        let command = Command::new(HOLOS, &["profile", "apply", id], &Source::ALL);
        self.run(command.done(done).settles(REPLUG));
    }
    /// Puts the settings of this moment into a profile that exists.
    pub fn update_profile(&mut self, id: &str) {
        let Some(p) = self.profiles.as_ref().and_then(|p| p.profiles.get(id)) else { return };
        let (name, note) = (if p.name.is_empty() { id.to_owned() } else { p.name.clone() }, p.description.clone());
        self.save(&name, &note, Some(id), format!("{name} updated"));
    }
    pub fn save_new_profile(&mut self) {
        let (name, note) = (self.name.text.trim().to_owned(), self.note.text.trim().to_owned());
        if name.is_empty() {
            return;
        }
        self.save(&name, &note, None, format!("{name} saved"));
        self.name = TextEdit::new("");
        self.note = TextEdit::new("");
    }
    fn save(&mut self, name: &str, note: &str, id: Option<&str>, done: String) {
        let mut args = vec!["profile", "save", name];
        if !note.is_empty() {
            args.extend(["--description", note]);
        }
        if let Some(id) = id {
            args.extend(["--id", id]);
        }
        self.run(Command::new(HOLOS, &args, &[Source::Profiles]).done(done));
    }
    pub fn delete_profile(&mut self, id: &str) {
        self.deleting = None;
        let Some(p) = &mut self.profiles else { return };
        let done = format!("{} deleted", p.name(id));
        p.profiles.remove(id);
        self.run(Command::new(HOLOS, &["profile", "delete", id], &[Source::Profiles]).done(done));
    }

    // Guided official-OTA firmware workflows (never flashes from Holos).

    fn run_fw_job(&mut self, job: FirmwareJob) {
        self.fw_error = None;
        self.fw_busy = Some(job.busy_label());
        let args = job.args();
        match &mut self.out {
            Out::System(system) => system.run_firmware(job),
            Out::Kept(kept) => {
                self.fw_busy = None;
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                kept.push(Command::new(HOLOS, &refs, &[Source::Firmware]));
            }
        }
    }

    pub fn check_firmware(&mut self) {
        if self.fw_busy.is_none() {
            self.run_fw_job(FirmwareJob::Check);
        }
    }

    pub fn open_firmware_review(&mut self) {
        self.fw_open = true;
        self.fw_error = None;
        if self.fw_busy.is_none() && !self.in_maintenance() {
            self.run_fw_job(FirmwareJob::Preflight);
        }
    }

    pub fn close_firmware_review(&mut self) {
        if !self.in_maintenance() {
            self.fw_open = false;
            self.fw_error = None;
        }
    }

    pub fn recheck_firmware_preflight(&mut self) {
        if self.fw_busy.is_none() {
            self.run_fw_job(FirmwareJob::Preflight);
        }
    }

    pub fn toggle_fw_ack(&mut self) {
        self.fw_ack_risk = !self.fw_ack_risk;
    }

    pub fn toggle_fw_builds(&mut self) {
        self.fw_show_builds = !self.fw_show_builds;
    }

    pub fn prepare_firmware(&mut self, recovery: bool) {
        if self.fw_busy.is_some() || !self.fw_ack_risk {
            return;
        }
        self.fw_open = true;
        self.run_fw_job(FirmwareJob::Prepare { recovery });
    }

    pub fn open_vendor_updater(&mut self, recovery: bool) {
        if self.fw_busy.is_some() {
            return;
        }
        let session_id = self.active_fw_session_id();
        self.run_fw_job(FirmwareJob::Open { session_id, recovery });
    }

    pub fn verify_firmware(&mut self) {
        if self.fw_busy.is_some() {
            return;
        }
        let session_id = self.active_fw_session_id();
        self.fw_audio_ok = None;
        self.run_fw_job(FirmwareJob::Verify { session_id });
    }

    pub fn finish_firmware(&mut self, force: bool) {
        if self.fw_busy.is_some() {
            return;
        }
        let session_id = self.active_fw_session_id();
        self.run_fw_job(FirmwareJob::Finish { session_id, force });
    }

    pub fn cancel_firmware(&mut self, force: bool) {
        if self.fw_busy.is_some() {
            return;
        }
        let session_id = self.active_fw_session_id();
        self.run_fw_job(FirmwareJob::Cancel { session_id, force });
    }

    pub fn test_firmware_audio(&mut self) {
        if self.fw_busy.is_some() {
            return;
        }
        self.run_fw_job(FirmwareJob::AudioTest);
    }

    pub fn confirm_fw_audio(&mut self, ok: bool) {
        self.fw_audio_ok = Some(ok);
    }

    pub fn open_vendor_url(&mut self, url: &str) {
        if !url.starts_with("https://") {
            return;
        }
        self.run(Command::new("xdg-open", &[url], &[]).done("Opened vendor page"));
    }

    pub fn firmware_replied(&mut self, result: Result<FirmwareReply, String>, tx: &mut Tx) -> bool {
        self.fw_busy = None;
        match result {
            Err(why) => {
                self.fw_error = Some(why.clone());
                self.say(why, true, tx)
            }
            Ok(FirmwareReply::Check(check)) => {
                self.fw_error = None;
                let msg = if check.update_available {
                    format!("Version {} available", check.target_label.as_deref().unwrap_or("update"))
                } else {
                    "Firmware is up to date".into()
                };
                self.fw_check = Some(check);
                self.say(msg, false, tx)
            }
            Ok(FirmwareReply::Preflight(pre)) => {
                self.fw_error = None;
                self.fw_preflight = Some(pre);
                true
            }
            Ok(FirmwareReply::Prepared(sess)) => {
                self.fw_error = None;
                self.fw_open = true;
                self.fw_verify = None;
                let phase = sess.phase.clone();
                let sid = sess.session_id.clone();
                if let Some(st) = &mut self.fw_status {
                    st.maintenance = Some(crate::model::MaintenanceInfo {
                        active: true,
                        kind: "firmware".into(),
                        phase,
                        session_id: Some(sid),
                        hardware_access_blocked: true,
                    });
                    st.session = Some(sess);
                }
                self.say("Maintenance active — ready to open XREAL's official updater".into(), false, tx)
            }
            Ok(FirmwareReply::Opened(rep)) => {
                self.fw_error = None;
                if let Some(st) = &mut self.fw_status {
                    if let Some(s) = &mut st.session {
                        s.phase = "vendor_updater_open".into();
                    }
                    if let Some(m) = &mut st.maintenance {
                        m.phase = "vendor_updater_open".into();
                    }
                }
                self.say(rep.message, false, tx)
            }
            Ok(FirmwareReply::Verified(rep)) => {
                self.fw_error = None;
                let msg = rep.summary.clone();
                let is_err = matches!(rep.outcome.as_str(), "incomplete" | "recovery_needed");
                self.fw_verify = Some(rep);
                self.say(msg, is_err, tx)
            }
            Ok(FirmwareReply::Released { canceled }) => {
                self.fw_error = None;
                self.fw_open = false;
                self.fw_ack_risk = false;
                self.fw_verify = None;
                if let Some(st) = &mut self.fw_status {
                    st.maintenance = None;
                    st.session = None;
                }
                if let Some(live) = &mut self.live {
                    live.maintenance = None;
                }
                self.refresh();
                self.say(
                    if canceled { "Firmware maintenance canceled" } else { "Firmware maintenance finished" }.into(),
                    false,
                    tx,
                )
            }
            Ok(FirmwareReply::AudioTested(msg)) => self.say(msg, false, tx),
        }
    }
}

fn hundredths(v: f32) -> f64 {
    (v as f64 * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenes;

    #[test]
    fn a_camera_that_stays_on_is_not_shown_as_off() {
        let on = scenes::camera(serde_json::json!({}));
        let mut s = scenes::with_hands(scenes::unplugged(Tab::Glasses), on);
        let live = s.live.clone();
        s.set_camera(false);
        assert!(!s.hear(live.clone()));
        assert_eq!(s.camera_on(), Some(false), "it may take a moment");
        s.asked.since = Instant::now().checked_sub(Asked::PATIENCE * 2);
        assert!(s.hear(live), "though the daemon says nothing new");
        assert_eq!(s.camera_on(), Some(true));
    }
}
