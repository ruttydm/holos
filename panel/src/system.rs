//! Everything outside this process: the `holos` and `holos-display` commands, the daemon's socket
//! and the Omarchy theme. All of it runs on threads of its own and reports back through the
//! window's [`AppHandle`], so that the interface never waits.
//!
//! The panel changes nothing by itself. What the glasses accept is decided by the allowlist in
//! `holos`.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rune::AppHandle;
use serde::Deserialize;

use crate::model::{
    Config, Display, FirmwareCheck, FirmwareOpenReport, FirmwarePreflight, FirmwareSession,
    FirmwareStatus, FirmwareVerify, Glasses, Live, Profiles,
};
use crate::state::State;
use crate::theme::Palette;

/// The daemon's command, and the one for the screens.
pub const HOLOS: &str = "holos";
pub const DISPLAY: &str = "holos-display";
pub const TERMINAL_LAUNCH: &str = "omarchy-launch-floating-terminal-with-presentation";

/// What they were called before Holos.
fn old_name(program: &str) -> Option<&'static str> {
    match program {
        HOLOS => Some("xreal-sense"),
        DISPLAY => Some("xreal"),
        _ => None,
    }
}

/// Runs `program`, or what it was called before if it isn't installed under its own name.
fn by_either_name<T>(program: &str, run: impl Fn(&str) -> std::io::Result<T>) -> std::io::Result<T> {
    match run(program) {
        Err(missing) if missing.kind() == ErrorKind::NotFound => {
            // If that isn't there either, the new name is the one to complain about.
            old_name(program).and_then(|old| run(old).ok()).ok_or(missing)
        }
        done => done,
    }
}

fn output<S: AsRef<std::ffi::OsStr>>(program: &str, args: &[S]) -> std::io::Result<std::process::Output> {
    by_either_name(program, |name| std::process::Command::new(name).args(args).stdin(Stdio::null()).output())
}

/// Where a part of the state comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Glasses,
    Display,
    Config,
    Profiles,
    Firmware,
}

impl Source {
    pub const ALL: [Self; 5] =
        [Self::Glasses, Self::Display, Self::Config, Self::Profiles, Self::Firmware];

    fn read(self) -> Option<Answer> {
        fn json<T: serde::de::DeserializeOwned>(program: &str, args: &[&str]) -> Option<T> {
            let out = output(program, args).ok()?;
            out.status.success().then(|| serde_json::from_slice(&out.stdout).ok()).flatten()
        }
        Some(match self {
            Self::Glasses => Answer::Glasses(json(HOLOS, &["glasses", "status"])?),
            Self::Display => Answer::Display(json(DISPLAY, &["status"])?),
            Self::Config => Answer::Config(Config(json(HOLOS, &["config", "get", "--json"])?)),
            Self::Profiles => Answer::Profiles(json(HOLOS, &["profile", "list", "--json"])?),
            Self::Firmware => Answer::Firmware(json(HOLOS, &["firmware", "status", "--json"])?),
        })
    }
}

pub enum Answer {
    Glasses(Glasses),
    Display(Display),
    Config(Config),
    Profiles(Profiles),
    Firmware(FirmwareStatus),
}

/// Typed firmware CLI job executed off the UI thread with explicit JSON error handling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FirmwareJob {
    Check,
    Preflight,
    Prepare { recovery: bool },
    Open { session_id: Option<String>, recovery: bool },
    Verify { session_id: Option<String> },
    Finish { session_id: Option<String>, force: bool },
    Cancel { session_id: Option<String>, force: bool },
    AudioTest,
}

impl FirmwareJob {
    pub fn args(&self) -> Vec<String> {
        let mut out = vec!["firmware".into()];
        match self {
            Self::Check => out.extend(["check".into(), "--json".into()]),
            Self::Preflight => out.extend(["preflight".into(), "--json".into()]),
            Self::Prepare { recovery } => {
                out.extend(["prepare".into(), "--acknowledge-risk".into()]);
                if *recovery {
                    out.push("--recovery".into());
                }
                out.push("--json".into());
            }
            Self::Open { session_id, recovery } => {
                out.push("open".into());
                if let Some(id) = session_id {
                    out.extend(["--session".into(), id.clone()]);
                }
                if *recovery {
                    out.push("--recovery".into());
                }
                out.push("--json".into());
            }
            Self::Verify { session_id } => {
                out.push("verify".into());
                if let Some(id) = session_id {
                    out.extend(["--session".into(), id.clone()]);
                }
                out.push("--json".into());
            }
            Self::Finish { session_id, force } => {
                out.push("finish".into());
                if let Some(id) = session_id {
                    out.extend(["--session".into(), id.clone()]);
                }
                if *force {
                    out.push("--force".into());
                }
                out.push("--json".into());
            }
            Self::Cancel { session_id, force } => {
                out.push("cancel".into());
                if let Some(id) = session_id {
                    out.extend(["--session".into(), id.clone()]);
                }
                if *force {
                    out.push("--force".into());
                }
                out.push("--json".into());
            }
            Self::AudioTest => out.extend(["audio-test".into(), "--json".into()]),
        }
        out
    }

    pub fn busy_label(&self) -> &'static str {
        match self {
            Self::Check => "Checking…",
            Self::Preflight => "Checking host…",
            Self::Prepare { .. } => "Preparing…",
            Self::Open { .. } => "Opening updater…",
            Self::Verify { .. } => "Verifying…",
            Self::Finish { .. } => "Finishing…",
            Self::Cancel { .. } => "Canceling…",
            Self::AudioTest => "Testing audio…",
        }
    }

    fn execute(&self) -> Result<FirmwareReply, String> {
        let args = self.args();
        let out = output(HOLOS, &args).map_err(|e| format!("Couldn't run {HOLOS}: {e}"))?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            let why = said
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .next_back()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("holos {} failed", args.join(" ")));
            return Err(why);
        }
        let parse_err = |e: serde_json::Error| format!("Invalid firmware response: {e}");
        Ok(match self {
            Self::Check => FirmwareReply::Check(serde_json::from_slice(&out.stdout).map_err(parse_err)?),
            Self::Preflight => FirmwareReply::Preflight(serde_json::from_slice(&out.stdout).map_err(parse_err)?),
            Self::Prepare { .. } => FirmwareReply::Prepared(serde_json::from_slice(&out.stdout).map_err(parse_err)?),
            Self::Open { .. } => FirmwareReply::Opened(serde_json::from_slice(&out.stdout).map_err(parse_err)?),
            Self::Verify { .. } => FirmwareReply::Verified(serde_json::from_slice(&out.stdout).map_err(parse_err)?),
            Self::Finish { .. } => FirmwareReply::Released { canceled: false },
            Self::Cancel { .. } => FirmwareReply::Released { canceled: true },
            Self::AudioTest => {
                let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(parse_err)?;
                let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("Played test chime").to_owned();
                FirmwareReply::AudioTested(msg)
            }
        })
    }
}

pub enum FirmwareReply {
    Check(FirmwareCheck),
    Preflight(FirmwarePreflight),
    Prepared(FirmwareSession),
    Opened(FirmwareOpenReport),
    Verified(FirmwareVerify),
    Released { canceled: bool },
    AudioTested(String),
}

/// One run of `holos` or `holos-display`.
#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    pub program: &'static str,
    pub args: Vec<String>,
    /// How many leading arguments say what is changed. The rest is the value: of several waiting
    /// changes to one setting, only the last is made.
    pub setting: usize,
    /// What to say when it worked, for changes that show nowhere else.
    pub done: Option<String>,
    /// What it may have changed.
    pub reads: &'static [Source],
    /// How long the glasses take to get there. What they report before that is on its way.
    pub settles: Duration,
    /// It takes long and has nothing to do with the other changes, so they don't wait for it.
    pub aside: bool,
    /// Spawns a separate interactive window (e.g. calibration terminal) and returns immediately.
    pub detached: bool,
}

impl Command {
    pub fn new(program: &'static str, args: &[&str], reads: &'static [Source]) -> Self {
        Self {
            program,
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            setting: args.len(),
            done: None,
            reads,
            settles: Duration::ZERO,
            aside: false,
            detached: false,
        }
    }
    /// The last argument is the setting's new value.
    pub fn sets(mut self) -> Self {
        self.setting = self.args.len() - 1;
        self
    }
    pub fn done(mut self, text: impl Into<String>) -> Self {
        self.done = Some(text.into());
        self
    }
    pub fn settles(mut self, after: Duration) -> Self {
        self.settles = after;
        self
    }
    pub fn aside(mut self) -> Self {
        self.aside = true;
        self
    }
    pub fn detached(mut self) -> Self {
        self.detached = true;
        self
    }
    pub fn replugs(&self) -> bool {
        self.settles == REPLUG
    }

    fn same_setting(&self, other: &Self) -> bool {
        self.setting < self.args.len()
            && self.program == other.program
            && self.setting == other.setting
            && self.args[..self.setting] == other.args[..other.setting]
    }

    fn run(&self) -> Result<(), String> {
        if self.detached {
            return std::process::Command::new(self.program)
                .args(&self.args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map(|_| ())
                .map_err(|e| format!("Couldn't launch {}: {e}", self.program));
        }
        let out = output(self.program, &self.args).map_err(|e| format!("Couldn't run {}: {e}", self.program))?;
        if out.status.success() {
            if self.args.first().is_some_and(|s| s == "hands")
                && self.args.iter().any(|s| s == "--save")
                && serde_json::from_slice::<serde_json::Value>(&out.stdout)
                    .ok()
                    .is_some_and(|v| v["daemon_updated"] == false)
            {
                return Err("Saved for next start. The running camera did not confirm the change.".into());
            }
            return Ok(());
        }
        let said = String::from_utf8_lossy(&out.stderr);
        let mut lines = said.lines().map(str::trim).filter(|l| !l.is_empty());
        // What takes long tells how far it is first, and what went wrong last.
        let why = if self.aside { lines.next_back() } else { lines.next() };
        Err(why.map_or_else(|| format!("{} {} failed", self.program, self.args.join(" ")), str::to_owned))
    }
}

/// The glasses drop their DisplayPort link to change mode, and are back after this.
pub const REPLUG: Duration = Duration::from_millis(2800);
/// They move the screen in half a second.
pub const GLIDE: Duration = Duration::from_millis(700);

/// Tells answers that are out of date from ones that count: while a change to a source waits or
/// runs, or once another was asked for, what was read before it would flick a control back.
#[derive(Default)]
struct Freshness {
    asked: [AtomicU64; 5],
    waiting: [AtomicU32; 5],
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Command>,
    running: bool,
}

impl Queue {
    /// Whether this one is there in its own right, rather than in the place of the one before it.
    fn add(&mut self, command: Command) -> bool {
        match self.waiting.back_mut() {
            Some(last) if last.same_setting(&command) => {
                *last = command;
                false
            }
            _ => {
                self.waiting.push_back(command);
                true
            }
        }
    }
}

struct Shared {
    handle: AppHandle<State>,
    queue: Mutex<Queue>,
    queued: Condvar,
    readers: [Sender<()>; 5],
    fresh: Freshness,
    hz: AtomicU32,
    socket: Mutex<Option<UnixStream>>,
    fw_seq: AtomicU64,
}

/// The way out of the window.
#[derive(Clone)]
pub struct System(Arc<Shared>);

impl System {
    pub fn start(handle: AppHandle<State>) -> Self {
        let (senders, receivers): (Vec<_>, Vec<_>) = Source::ALL.iter().map(|_| channel::<()>()).unzip();
        let system = Self(Arc::new(Shared {
            handle,
            queue: Mutex::default(),
            queued: Condvar::new(),
            readers: senders.try_into().expect("one per source"),
            fresh: Freshness::default(),
            hz: AtomicU32::new(QUIET_HZ),
            socket: Mutex::default(),
            fw_seq: AtomicU64::new(0),
        }));
        for (source, asked) in Source::ALL.into_iter().zip(receivers) {
            let s = system.clone();
            spawn("read", move || s.serve_reads(source, asked));
        }
        for (name, serve) in [
            ("commands", Self::serve_commands as fn(&Self)),
            ("socket", Self::serve_socket),
            ("theme", Self::serve_theme),
        ] {
            let s = system.clone();
            spawn(name, move || serve(&s));
        }
        system
    }

    pub fn read(&self, sources: &[Source]) {
        for source in sources {
            self.0.readers[*source as usize].send(()).ok();
        }
    }

    /// Execute one typed firmware workflow command asynchronously, discarding stale replies.
    pub fn run_firmware(&self, job: FirmwareJob) {
        let seq = self.0.fw_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let system = self.clone();
        spawn("firmware", move || {
            let result = job.execute();
            let current = system.0.fw_seq.load(Ordering::SeqCst) == seq;
            system.0.handle.update_if(move |state, tx| {
                if !current {
                    return false;
                }
                state.firmware_replied(result, tx)
            });
            system.read(&[Source::Firmware, Source::Display]);
        });
    }

    /// Runs it after what waits already. `false` if it takes the place of the change before it.
    pub fn run(&self, command: Command) -> bool {
        if command.aside {
            let handle = self.0.handle.clone();
            spawn("aside", move || {
                let result = command.run();
                handle.update_if(move |state, tx| state.models_came(result, tx));
            });
            return true;
        }
        let reads = command.reads;
        for source in reads {
            self.0.fresh.asked[*source as usize].fetch_add(1, Ordering::SeqCst);
        }
        let mut queue = self.0.queue.lock().unwrap();
        let added = queue.add(command);
        if added {
            for source in reads {
                self.0.fresh.waiting[*source as usize].fetch_add(1, Ordering::SeqCst);
            }
        }
        self.0.queued.notify_all();
        added
    }

    /// Waits until every change is made, for when the window closes right after one.
    pub fn finish_queue(&self) {
        let queue = self.0.queue.lock().unwrap();
        drop(self.0.queued.wait_while(queue, |q| q.running || !q.waiting.is_empty()).unwrap());
    }

    /// How often the daemon reports. Costs it and this window nothing much at rest.
    pub fn set_rate(&self, hz: u32) {
        if self.0.hz.swap(hz, Ordering::SeqCst) != hz
            && let Some(socket) = self.0.socket.lock().unwrap().as_mut()
        {
            if subscribe(socket, hz).is_err() {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn serve_reads(&self, source: Source, asked: Receiver<()>) {
        let i = source as usize;
        while asked.recv().is_ok() {
            // One read answers everyone who asked before it began.
            while asked.try_recv().is_ok() {}
            let before = self.0.fresh.asked[i].load(Ordering::SeqCst);
            let Some(answer) = source.read() else { continue };
            let s = self.0.clone();
            self.0.handle.update_if(move |state, _| {
                let current =
                    s.fresh.asked[i].load(Ordering::SeqCst) == before && s.fresh.waiting[i].load(Ordering::SeqCst) == 0;
                current && state.learn(answer)
            });
        }
    }

    fn serve_commands(&self) {
        loop {
            let command = {
                let queue = self.0.queue.lock().unwrap();
                let mut queue = self.0.queued.wait_while(queue, |q| q.waiting.is_empty()).unwrap();
                queue.running = true;
                queue.waiting.pop_front().expect("not empty")
            };
            let result = command.run();
            self.0.queue.lock().unwrap().running = false;
            self.0.queued.notify_all();
            // Until the glasses have settled, no answer about them counts.
            let settling = result.is_ok() && !command.settles.is_zero();
            let (later, now): (Vec<_>, Vec<_>) =
                command.reads.iter().copied().partition(|s| settling && matches!(s, Source::Glasses | Source::Display));
            self.finish(&now);
            let done = command.done.clone();
            self.0.handle.update_if(move |state, tx| match (result, done) {
                (Err(why), _) => state.failed(why, tx),
                (Ok(()), Some(text)) => state.say(text, false, tx),
                (Ok(()), None) => false,
            });
            let (system, replugs) = (self.clone(), command.replugs());
            let settled = move || {
                system.finish(&later);
                if replugs {
                    system.0.handle.update(|state, _| state.replugging = state.replugging.saturating_sub(1));
                }
            };
            if settling {
                spawn("settle", move || {
                    thread::sleep(command.settles);
                    settled();
                });
            } else {
                settled();
            }
        }
    }

    /// A change is through: these sources can be believed again.
    fn finish(&self, sources: &[Source]) {
        for source in sources {
            self.0.fresh.waiting[*source as usize].fetch_sub(1, Ordering::SeqCst);
        }
        self.read(sources);
    }

    fn serve_socket(&self) {
        let mut reported_missing = false;
        loop {
            // One that nobody listens on any more is no reason not to try the other.
            if let Some(socket) = socket_paths().iter().find_map(|path| UnixStream::connect(path).ok()) {
                self.listen(socket);
                *self.0.socket.lock().unwrap() = None;
                self.0.handle.update_if(|state, _| state.hear(None));
                reported_missing = true;
            } else if !reported_missing {
                // Cold start with holosd stopped: flip immediately from optimistic default to missing.
                self.0.handle.update_if(|state, _| state.hear(None));
                reported_missing = true;
            }
            thread::sleep(Duration::from_millis(1500));
        }
    }

    fn listen(&self, mut socket: UnixStream) {
        if socket.set_write_timeout(Some(Duration::from_millis(100))).is_err() {
            return;
        }
        let Ok(reader) = socket.try_clone() else { return };
        {
            let mut shared = self.0.socket.lock().unwrap();
            if subscribe(&mut socket, self.0.hz.load(Ordering::SeqCst)).is_err() {
                return;
            }
            *shared = Some(socket);
        }
        let latest: Arc<Mutex<Option<Live>>> = Arc::new(Mutex::new(None));
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { return };
            match serde_json::from_str::<Line>(&line) {
                Ok(Line::State(live)) => {
                    // Coalesce bursts so the Rune UI thread always renders the freshest frame
                    // with zero queue lag even if a frame takes longer than the socket cadence.
                    let should_wake = {
                        let mut slot = latest.lock().unwrap();
                        let was_empty = slot.is_none();
                        *slot = Some(live);
                        was_empty
                    };
                    if should_wake {
                        let s = self.clone();
                        let slot = latest.clone();
                        self.0.handle.update_if(move |state, _| {
                            let Some(live) = slot.lock().unwrap().take() else {
                                return false;
                            };
                            let plugged = state.live.as_ref().is_some_and(|l| l.connected) != live.connected;
                            if plugged {
                                s.read(&[Source::Glasses, Source::Display]);
                            }
                            state.hear(Some(live))
                        });
                    }
                }
                Ok(Line::Event { event }) => match event.as_str() {
                    "connected" | "disconnected" => self.read(&Source::ALL),
                    "maintenance_changed" => {
                        self.read(&[Source::Firmware, Source::Display]);
                        if let Some(socket) = self.0.socket.lock().unwrap().as_mut() {
                            writeln!(socket, r#"{{"cmd":"status"}}"#).ok();
                        }
                    }
                    "config_reloaded" | "hands_state_changed" | "acoustic_state_changed" => {
                        if event == "config_reloaded" {
                            self.read(&[Source::Config]);
                        }
                        // States over the asked rate are dropped, and when the camera stops there
                        // is no later one. This gets the one that counts.
                        if let Some(socket) = self.0.socket.lock().unwrap().as_mut() {
                            writeln!(socket, r#"{{"cmd":"status"}}"#).ok();
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    /// Omarchy swaps the files under `current` when the theme changes.
    fn serve_theme(&self) {
        use inotify::{Inotify, WatchMask};
        let Some(dir) = std::env::home_dir().map(|h| h.join(".local/state/omarchy/current")) else { return };
        let Ok(mut inotify) = Inotify::init() else { return };
        let changes = WatchMask::CREATE | WatchMask::MOVED_TO | WatchMask::CLOSE_WRITE | WatchMask::DELETE;
        if inotify.watches().add(dir, changes).is_err() {
            return;
        }
        let mut buffer = [0; 4096];
        while inotify.read_events_blocking(&mut buffer).is_ok() {
            // Let the whole swap land, then look once.
            thread::sleep(Duration::from_millis(120));
            while inotify.read_events(&mut buffer).is_ok_and(|mut e| e.next().is_some()) {}
            if let Some(palette) = Palette::read() {
                self.0.handle.update_if(move |state, tx| state.set_palette(palette, tx));
            }
        }
    }
}

/// Reports a second while nothing on screen moves with the head or a hand, and while it does.
pub const QUIET_HZ: u32 = 2;
pub const MOVING_HZ: u32 = 30;
pub const HIDDEN_HZ: u32 = 1;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Line {
    State(Live),
    Event {
        event: String,
    },
    #[serde(other)]
    Other,
}

fn subscribe(socket: &mut UnixStream, hz: u32) -> std::io::Result<()> {
    writeln!(socket, r#"{{"cmd":"subscribe","rate_hz":{hz},"events_only":false}}"#)
}

fn socket_paths() -> [PathBuf; 2] {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata("/proc/self").map_or(0, |m| m.uid());
    sockets(std::env::var_os("XDG_RUNTIME_DIR"), uid)
}

/// Where the daemon listens, and where it did before it was called Holos.
fn sockets(runtime_dir: Option<OsString>, uid: u32) -> [PathBuf; 2] {
    ["holos", "xreal-sense"].map(|name| match runtime_dir.as_ref().filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir).join(format!("{name}.sock")),
        None => PathBuf::from(format!("/tmp/{name}-{uid}.sock")),
    })
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    thread::Builder::new().name(format!("panel-{name}")).stack_size(256 * 1024).spawn(f).expect("a thread");
}

/// What the first frame shows. Reading takes some 30 ms, which overlaps the window's own start.
#[derive(Default)]
pub struct First {
    pub palette: Option<Palette>,
    pub answers: Vec<Answer>,
}

impl First {
    /// Reads everything at once, and doesn't hold the window up for what takes long.
    pub fn read() -> Self {
        enum Found {
            Palette(Option<Palette>),
            Answer(Option<Answer>),
        }
        let (tx, rx) = channel();
        let theme = tx.clone();
        spawn("first", move || drop(theme.send(Found::Palette(Palette::read()))));
        for source in Source::ALL {
            let tx = tx.clone();
            spawn("first", move || drop(tx.send(Found::Answer(source.read()))));
        }
        drop(tx);
        let mut first = Self::default();
        let deadline = Instant::now() + Duration::from_millis(300);
        while let Ok(found) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            match found {
                Found::Palette(p) => first.palette = p,
                Found::Answer(a) => first.answers.extend(a),
            }
        }
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_to_one_setting_replace_each_other() {
        let set = |what, value| Command::new(HOLOS, &["glasses", "set", what, value], &[]).sets();
        assert!(set("brightness", "3").same_setting(&set("brightness", "4")));
        assert!(!set("brightness", "3").same_setting(&set("dimmer", "clear")));
        let toggle = Command::new(DISPLAY, &["laptop", "toggle"], &[]);
        assert!(!toggle.same_setting(&toggle), "two toggles are not one");
    }

    #[test]
    fn the_old_commands_stand_in_for_missing_new_ones() {
        let installed = |names: &'static [&str]| {
            move |name: &str| if names.contains(&name) { Ok(name.to_owned()) } else { Err(ErrorKind::NotFound.into()) }
        };
        let holos = |names| by_either_name(HOLOS, installed(names)).ok();
        assert_eq!(holos(&["holos", "xreal-sense"]).as_deref(), Some("holos"));
        assert_eq!(holos(&["xreal-sense"]).as_deref(), Some("xreal-sense"));
        assert_eq!(holos(&[]), None);
        assert_eq!(by_either_name(DISPLAY, installed(&["xreal"])).unwrap(), "xreal");
        // One that is there but can't run is not missing.
        let denied = by_either_name(HOLOS, |name| match name {
            HOLOS => Err(std::io::Error::from(ErrorKind::PermissionDenied)),
            _ => Ok(()),
        });
        assert_eq!(denied.unwrap_err().kind(), ErrorKind::PermissionDenied);
    }

    #[test]
    fn the_new_socket_is_tried_first() {
        let paths = |dir: Option<&str>| sockets(dir.map(Into::into), 1000).map(|p| p.display().to_string());
        assert_eq!(paths(Some("/run/user/1000")), ["/run/user/1000/holos.sock", "/run/user/1000/xreal-sense.sock"]);
        assert_eq!(paths(None), ["/tmp/holos-1000.sock", "/tmp/xreal-sense-1000.sock"]);
        assert_eq!(paths(Some("")), paths(None));
    }

    #[test]
    fn what_takes_long_says_last_what_went_wrong() {
        let script = "echo 'downloading' >&2; echo 'no network' >&2; exit 1";
        let command = Command::new("sh", &["-c", script], &[]);
        assert_eq!(command.run(), Err("downloading".into()));
        assert_eq!(command.aside().run(), Err("no network".into()));
    }

    #[test]
    fn a_waiting_change_gives_way_to_the_next_of_its_kind() {
        let set = |what, value| Command::new(HOLOS, &["glasses", "set", what, value], &[]).sets();
        let mut queue = Queue::default();
        assert!(queue.add(set("mode-3d", "on")));
        assert!(!queue.add(set("mode-3d", "off")), "it counts once");
        assert!(queue.add(set("brightness", "3")));
        assert!(queue.add(set("mode-3d", "on")), "in the order they were asked for");
        let values: Vec<_> = queue.waiting.iter().map(|c| c.args.last().unwrap().as_str()).collect();
        assert_eq!(values, ["off", "3", "on"]);
    }

    #[test]
    fn hands_subscription_requests_moving_hz() {
        let (mut client, server) = UnixStream::pair().unwrap();
        subscribe(&mut client, MOVING_HZ).unwrap();
        let line = BufReader::new(server).lines().next().unwrap().unwrap();
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(msg["cmd"], "subscribe");
        assert_eq!(msg["rate_hz"], MOVING_HZ);
        assert_eq!(msg["events_only"], false);
    }

    #[test]
    fn socket_lines_are_told_apart() {
        let state = r#"{"v":1,"type":"state","ts_ms":1,"connected":true,"device":{"product":"XREAL 1S","imu_hz":1000.0},
            "worn":{"state":"worn","worn":true,"confidence":0.95,"source":"motion","since_ms":1,"motion":{"gyro_rms":0.0132}},
            "pose":{"quat":[1,0,0,0],"euler_deg":{"yaw":-5.5,"pitch":16.2,"roll":-5.7},"temperature_c":41.5,"calibrated":true}}"#;
        let Ok(Line::State(live)) = serde_json::from_str(state) else { panic!("a state") };
        assert_eq!(live.worn.state, "worn");
        assert_eq!(live.pose.unwrap().euler_deg.pitch, 16.2);
        let unplugged = r#"{"v":1,"type":"state","ts_ms":1,"connected":false,"device":null,
            "worn":{"state":"unknown","worn":null,"confidence":0.0,"source":"none","since_ms":0,"motion":null},"pose":null}"#;
        assert!(matches!(serde_json::from_str(unplugged), Ok(Line::State(Live { connected: false, pose: None, .. }))));
        let hands = r#"{"v":2,"type":"state","connected":false,"device":null,"worn":{"state":"unknown"},"pose":null,
            "hands":{"enabled":true,"active":false,"mode":"spatial","source":"none","fps":0.0,"sleeping":false,
                "models_ready":false,"error":"no camera","hands":[],"gesture":{"kind":"none"}}}"#;
        let Ok(Line::State(live)) = serde_json::from_str(hands) else { panic!("a state") };
        assert_eq!(live.hands.unwrap().error.as_deref(), Some("no camera"));
        let event = r#"{"v":1,"type":"event","event":"config_reloaded","ts_ms":1}"#;
        assert!(matches!(serde_json::from_str(event), Ok(Line::Event { event }) if event == "config_reloaded"));
        assert!(matches!(serde_json::from_str(r#"{"type":"ack","cmd":"recenter"}"#), Ok(Line::Other)));
    }
}
