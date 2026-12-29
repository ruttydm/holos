//! The six pages.

use rune::{Color, El, TextEdit, col, el, icon, row, text};
use rune_kit::TextInput;

use super::parts::{
    CONTROL, Range, Tone, button, card, choice, fact, folded, icon_button, notice, section, slider, toggle, told,
};
use super::{icons, scenery};
use crate::model::{Mode, Pose, Profile, Sensitivity, Style, color_name, human_sound_name, is_on};
use crate::state::State;
use crate::theme::{BODY, GLIDE, LABEL, Look, NOTE, STRONG, digits};

fn owned(options: &[(&str, &'static str)]) -> Vec<(String, &'static str)> {
    options.iter().map(|(value, name)| ((*value).to_owned(), *name)).collect()
}

pub fn glasses(s: &State) -> Vec<El> {
    let l = &s.look;
    let unknown = Default::default();
    let g = s.glasses.as_ref().filter(|g| g.connected).unwrap_or(&unknown);
    let reach = s.in_reach();
    let can = s.can();
    let badge = s.live.as_ref().filter(|l| l.connected).and_then(|l| l.device.as_ref()?.badge());

    let first = if !s.plugged_in() && s.has_glasses() {
        let kind = badge.map(|b| format!("{b}. ")).unwrap_or_default();
        notice(
            l,
            "unread",
            &icons::GLASSES,
            &format!("{} connected", super::product(s)),
            &format!("{kind}Their settings can't be read now. Head tracking works without."),
            None,
        )
    } else if !s.plugged_in() {
        notice(
            l,
            "unplugged",
            &icons::PLUG,
            "The glasses aren't connected",
            "Plug them in to change what is on this page. Hands, profiles and automation work without them.",
            None,
        )
    } else {
        let d = s.display.as_ref().filter(|d| d.connected);
        let resolution = d.map(|d| format!("{} × {}  ·  {} Hz", d.width, d.height, d.refresh));
        scenery::view_through(l, g, resolution, badge)
    };
    let locked = (s.plugged_in() && !s.control_allowed()).then(|| {
        let allow =
            button(l, "allow", "Allow", None, Tone::Main, true, |s, _| s.set_flag("glasses_control.enabled", true));
        notice(
            l,
            "locked",
            &icons::LOCK,
            "Changing the glasses is turned off",
            "Everything here is read-only until you allow it.",
            Some(allow),
        )
    });

    let brightness = Range {
        value: g.brightness.map(|b| b as f32),
        min: 0.0,
        max: g.brightness_max() as f32,
        step: 1.0,
        shown: g.brightness.map(|b| b.to_string()).unwrap_or_default(),
        enabled: reach,
    };
    let color = Range {
        value: g.color_temp.map(|t| t as f32),
        min: 0.0,
        max: g.color_temp_max() as f32,
        step: 1.0,
        shown: g.color_temp.map(color_name).unwrap_or_default(),
        enabled: reach,
    };
    let lenses = owned(&[("clear", "Clear"), ("shade", "Shade"), ("theater", "Theater")]);
    // What these glasses can't do isn't there. A section with nothing left in it isn't either.
    let filled = |key: &str, title: &str, rows: Vec<Option<El>>| {
        let rows: Vec<El> = rows.into_iter().flatten().collect();
        (!rows.is_empty()).then(|| section(l, key, title, rows))
    };
    let picture = filled(
        "picture",
        "Picture",
        vec![
            can.brightness.then(|| {
                slider(l, "brightness", "Brightness", brightness, |s, v, _| s.set_brightness(v.round() as u32))
            }),
            can.color_temp.then(|| slider(l, "color", "Color", color, |s, v, _| s.set_color_temp(v.round() as u32))),
            can.dimmer
                .then(|| choice(l, "lenses", "Lenses", "", &lenses, g.dimmer.as_ref(), reach, |s, v| s.set_dimmer(v))),
        ],
    );

    let modes = [(false, "2D"), (true, "3D side by side")];
    let mut hung = Vec::new();
    if let (true, Some(size), Some(away)) = (can.screen_size_distance, g.screen_size_pct, g.screen_distance_m) {
        let inches = g.screen_diagonal_in.map(|i| format!(" · {i}\u{2033}")).unwrap_or_default();
        let size = Range {
            value: Some(size as f32),
            min: g.screen_size_min_pct.unwrap_or(80) as f32,
            max: g.screen_size_max_pct.unwrap_or(130) as f32,
            step: 1.0,
            shown: format!("{size}%{inches}"),
            enabled: reach,
        };
        let away = Range {
            value: Some(away as f32),
            min: g.screen_distance_min_m.unwrap_or(1.0) as f32,
            max: g.screen_distance_max_m.unwrap_or(10.0) as f32,
            step: 0.1,
            shown: format!("{away:.1} m"),
            enabled: reach,
        };
        hung.push(slider(l, "size", "Size", size, |s, v, done| s.set_screen_size(v.round() as u32, done)));
        hung.push(slider(l, "distance", "Distance", away, |s, v, done| {
            s.set_screen_distance((v as f64 * 10.0).round() / 10.0, done)
        }));
    }
    let mut rows: Vec<Option<El>> = hung.into_iter().map(Some).collect();
    rows.extend([
        can.ultrawide.then(|| {
            toggle(
                l,
                "ultrawide",
                "UltraWide",
                "21:9 instead of 16:10. The screen goes away for about two seconds.",
                g.ultrawide,
                reach,
                State::set_ultrawide,
            )
        }),
        can.stabilizer.then(|| {
            toggle(
                l,
                "stabilizer",
                "Stabilizer",
                "Smooths small shakes while the screen follows you",
                g.stabilizer,
                reach,
                State::set_stabilizer,
            )
        }),
        can.mode_3d.then(|| choice(l, "input", "Input", "", &modes, g.mode_3d.as_ref(), reach, |s, v| s.set_3d(*v))),
    ]);
    let screen = filled("screen", "Screen", rows);

    let times =
        owned(&[("30s", "30 s"), ("5m", "5 m"), ("10m", "10 m"), ("20m", "20 m"), ("1h", "1 h"), ("never", "Never")]);
    let power = filled(
        "power",
        "Power",
        vec![
            can.auto_shutdown.then(|| {
                choice(l, "off-after", "Turn off after", "", &times, g.auto_shutdown.as_ref(), reach, |s, v| {
                    s.set_auto_shutdown(v)
                })
            }),
            can.proximity_sleep.then(|| {
                toggle(
                    l,
                    "sleep",
                    "Sleep when taken off",
                    "Uses the glasses' own proximity sensor",
                    g.proximity_sleep,
                    reach,
                    State::set_proximity_sleep,
                )
            }),
        ],
    );
    let less = (can != Default::default()).then(|| {
        text(format!("Only what Holos can change on the {} is shown.", super::product(s)))
            .key("less")
            .font(NOTE)
            .color(l.muted)
            .px(12.0)
            .wrap()
    });
    let mut page = vec![first];
    page.extend(locked);
    page.extend([picture, screen, power, less].into_iter().flatten());
    page
}

/// The hands, with or without glasses.
pub fn hands(s: &State) -> Vec<El> {
    let l = &s.look;
    let live = s.hands();
    // Without the daemon there is no camera, whatever is saved.
    let on = s.camera_on() == Some(true) && s.live.is_some();
    let mode = s.hands_mode();
    let known = s.flag("hands.enabled").is_some() || live.is_some();
    let guard = s.number("hands.keyboard_guard_y").map(|y| y as f32);

    let mut page = Vec::new();
    if s.live.is_none() {
        page.push(daemon_missing(l));
    } else if s.config.is_some() && !known {
        let title = "The daemon that runs doesn't know about hands yet";
        let note = "Start the new one with: systemctl --user restart holosd";
        page.push(notice(l, "old-daemon", &icons::WARNING, title, note, None));
    }
    if let Some(why) = live.filter(|_| on).and_then(|h| h.error.as_deref()) {
        page.push(notice(l, "error", &icons::WARNING, "Hand tracking isn't running", why, None));
    }
    let line = guard.filter(|y| mode == Some(Mode::Desktop) && *y < 1.0);
    page.push(scenery::hands_view(l, on, live, line));

    let modes = Mode::ALL.map(|m| (m, m.name()));
    let mode_note = mode.map_or("", Mode::note);
    let promise = "Off until you turn it on. Turning it off stops the camera at once. After a restart it is as you left \
                   it. Pictures are only looked at on this computer, and never kept.";
    page.push(section(
        l,
        "camera",
        "Camera",
        [
            toggle(l, "tracking", "Camera hand tracking", promise, s.camera_on(), true, State::set_camera),
            choice(l, "mode", "Hands are for", mode_note, &modes, mode.as_ref(), known, |s, m| s.set_hands_mode(*m)),
            models(s),
            told(l, "source", "Camera in use", &source(s, on), None),
        ],
    ));
    page.push(tuning(s, guard));
    page.push(gestures(s));
    page
}

fn daemon_missing(l: &Look) -> El {
    let note = "Start it with: systemctl --user start holosd";
    notice(l, "no-daemon", &icons::WARNING, "Holos isn't running", note, None)
}

fn models(s: &State) -> El {
    let l = &s.look;
    let ready = s.hands().map(|h| h.models_ready);
    let note = match ready {
        Some(true) => "Installed · MediaPipe ONNX",
        Some(false) => "Not installed",
        None => "Not known while the daemon doesn't say",
    };
    let fetch = (ready == Some(false)).then(|| {
        let name = if s.downloading { "Downloading…" } else { "Download Models (~8 MB)" };
        button(l, "download", name, Some(&icons::DOWNLOAD), Tone::Main, !s.downloading, |s, _| s.fetch_models())
    });
    told(l, "models", "Hand models", note, fetch)
}

/// Which camera it is, as far as the daemon says.
fn source(s: &State, on: bool) -> String {
    let saved = s.config.as_ref().and_then(|c| c.text("hands.camera_device")).unwrap_or("auto");
    let wanted = if saved == "auto" { "first one found (auto)" } else { saved };
    match s.hands().filter(|_| on).map(|h| h.source.as_str()) {
        None | Some("" | "none") => format!("None now. When it is on: {wanted}"),
        Some("webcam") => format!("Webcam, {wanted}"),
        Some("external" | "injected") => "None. Another program sends the hands.".into(),
        Some(device) => device.into(),
    }
}

fn tuning(s: &State, guard: Option<f32>) -> El {
    let l = &s.look;
    let dials = owned(&[("auto", "Auto"), ("volume", "Volume"), ("brightness", "Brightness"), ("none", "Off")]);
    let dial = s.config.as_ref().and_then(|c| c.text("hands.desktop_bindings.wrist_dial")).map(str::to_owned);
    let dial_note = "What a pinch and a twist turns. Auto is brightness with glasses, volume without.";
    let rates = [(15.0, "15 Hz"), (25.0, "25 Hz"), (30.0, "30 Hz")];
    let rate = s.number("hands.target_fps");
    let rate_note = "Lower is easier on the battery; applies immediately.";
    let pinch = s.number("hands.pinch_engage_ratio").map(|v| v as f32);
    let ignored = |y: f32| match ((1.0 - y) * 100.0).round() as i32 {
        0 => "Off".to_owned(),
        share => format!("Bottom {share}%"),
    };
    let guard = Range {
        value: guard,
        min: 0.65,
        max: 1.0,
        step: 0.01,
        shown: guard.map(ignored).unwrap_or_default(),
        enabled: true,
    };
    let pinch = Range {
        value: pinch,
        min: 0.30,
        max: 0.65,
        step: 0.01,
        shown: pinch.map(|v| format!("{v:.2}")).unwrap_or_default(),
        enabled: true,
    };
    section(
        l,
        "tuning",
        "Tuning",
        [
            choice(l, "dial", "Wrist dial", dial_note, &dials, dial.as_ref(), dial.is_some(), |s, v| {
                s.set_text("hands.desktop_bindings.wrist_dial", v)
            }),
            slider(l, "guard-zone", "Keyboard guard", guard, |s, v, done| s.set_guard(v, done)),
            slider(l, "pinch", "Pinch sensitivity", pinch, |s, v, done| s.set_pinch(v, done)),
            choice(l, "fps", "Target rate", rate_note, &rates, rate.as_ref(), rate.is_some(), |s, v| {
                s.set_number("hands.target_fps", *v)
            }),
        ],
    )
}

/// What the hands do on the desktop, as it is set up now.
fn gestures(s: &State) -> El {
    let l = &s.look;
    // The commands the daemon comes with, by what they do. Others are shown as they are.
    let does = |gesture: &str, usual: &[&str], meaning: &str| {
        let words = s.config.as_ref().and_then(|c| c.words(&format!("hands.desktop_bindings.{gesture}")));
        match words {
            None => "–".to_owned(),
            Some(w) if w.is_empty() => "Nothing".into(),
            Some(w) if w == usual => meaning.into(),
            Some(w) => w.join(" "),
        }
    };
    let workspace = |to| ["hyprctl", "dispatch", "workspace", to];
    let dial = match s.config.as_ref().and_then(|c| c.text("hands.desktop_bindings.wrist_dial")) {
        None => "–",
        Some("none") => "Nothing",
        // Without glasses the daemon turns the volume, whatever is chosen.
        Some("auto" | "brightness") if s.has_glasses() => "Glasses brightness",
        Some(_) => "Volume",
    };
    let mut rows = vec![
        fact(l, "Pinch + Swipe Left", does("swipe_left", &workspace("r-1"), "Previous workspace")),
        fact(l, "Pinch + Swipe Right", does("swipe_right", &workspace("r+1"), "Next workspace")),
        fact(l, "Pinch + Swipe Up", does("swipe_up", &["hyprctl", "dispatch", "togglespecialworkspace"], "Scratchpad")),
        fact(l, "Pinch + Twist Wrist", dial),
        fact(l, "Open Palm Hold", does("open_palm_hold", &["playerctl", "play-pause"], "Play / Pause media")),
    ];
    // These do nothing unless someone set them up.
    for (gesture, name) in [("swipe_down", "Pinch + Swipe Down"), ("point_dwell", "Point and Wait")] {
        let what = does(gesture, &[], "");
        if !matches!(what.as_str(), "–" | "Nothing") {
            rows.push(fact(l, name, what));
        }
    }
    let title = match s.hands_mode() {
        Some(Mode::Desktop) | None => "Gestures",
        Some(_) => "Gestures in Desktop mode",
    };
    section(l, "gestures", title, rows)
}

/// Non-language mouth-sound triggers, with or without glasses.
pub fn acoustic(s: &State) -> Vec<El> {
    let l = &s.look;
    let live = s.acoustic();
    let on = s.mic_on() == Some(true) && s.live.is_some();
    let mode = s.acoustic_mode();
    let known = s.flag("acoustic.enabled").is_some() || live.is_some();

    let mut page = Vec::new();
    if s.live.is_none() {
        page.push(daemon_missing(l));
    } else if s.config.is_some() && !known {
        let title = "The daemon that runs doesn't know about acoustic triggers yet";
        let note = "Start the new one with: systemctl --user restart holosd";
        page.push(notice(l, "old-daemon", &icons::WARNING, title, note, None));
    }
    if let Some(why) = live.filter(|_| on).and_then(|a| a.error.as_deref()) {
        page.push(notice(l, "error", &icons::WARNING, "Acoustic triggers aren't listening", why, None));
    }
    page.push(scenery::acoustic_view(l, s.live.is_some(), on, live));

    if let Some(cal) = live.and_then(|a| a.calibration.as_ref()) {
        if matches!(cal.stage.as_str(), "warmup" | "recording") {
            let cancel_btn = button(l, "cancel-calibration", "Cancel", None, Tone::Danger, true, |s, _| {
                s.cancel_calibration();
            });
            let title = format!("Calibrating {}", human_sound_name(&cal.sound));
            let note = "Desktop triggers stay paused while recording. Only compact spectral signatures are saved.";
            page.push(notice(l, "calibrating-banner", &icons::ACOUSTIC, &title, note, Some(cancel_btn)));
        } else if cal.stage == "error" {
            page.push(notice(l, "cal-error", &icons::WARNING, "Calibration failed", &cal.message, None));
        }
    }

    let modes = Mode::ALL.map(|m| (m, m.name()));
    let mode_note = match mode {
        Some(Mode::Desktop) => {
            "Hands-free companion shortcuts beside mouse & keyboard: double click switches workspaces, lip pop pauses media."
        }
        Some(Mode::Spatial) => {
            "Clicks and hiss clutch stream straight over holos.sock for 3D apps. Desktop bindings stay off."
        }
        Some(Mode::Passthrough) => "Triggers and holds go out over holos.sock only. Nothing on the desktop reacts.",
        None => "",
    };
    let promise = "Off until you turn it on. Turning it off releases the microphone at once. Audio is analyzed locally \
                   and never kept or sent anywhere.";
    let test_btn = button(l, "test-meter", "Live test", None, Tone::Plain, true, |s, _| {
        s.launch_acoustic_test();
    });
    page.push(section(
        l,
        "microphone",
        "Microphone",
        [
            toggle(l, "listening", "Acoustic triggers", promise, s.mic_on(), true, State::set_mic),
            choice(
                l,
                "mode",
                "Sounds are for",
                mode_note,
                &modes,
                mode.as_ref(),
                known,
                |s, m| s.set_acoustic_mode(*m),
            ),
            told(l, "source", "Microphone in use", &acoustic_source(s, on), Some(test_btn)),
        ],
    ));

    page.push(acoustic_calibration_section(s, known));
    page.push(acoustic_triggers_list(s));

    let snr = s.number("acoustic.vad_snr_db").map(|v| v as f32);
    let snr_range = Range {
        value: snr,
        min: 6.0,
        max: 24.0,
        step: 0.5,
        shown: snr.map(|v| format!("+{v:.1} dB")).unwrap_or_default(),
        enabled: known,
    };
    let gap = s.number("acoustic.double_click_window_ms").map(|v| v as f32);
    let gap_range = Range {
        value: gap,
        min: 200.0,
        max: 650.0,
        step: 10.0,
        shown: gap.map(|v| format!("{v:.0} ms")).unwrap_or_default(),
        enabled: known,
    };
    page.push(section(
        l,
        "guards",
        "Guards & sensitivity",
        [
            slider(l, "vad-snr", "Trigger threshold", snr_range, |s, v, done| s.set_vad_snr(v, done)),
            slider(l, "double-click-gap", "Double-click gap", gap_range, |s, v, done| {
                s.set_double_click_gap(v, done)
            }),
            toggle(
                l,
                "typing-guard",
                "Keyboard typing guard",
                "Suppresses rhythmic keystroke bursts and laptop-chassis thuds while typing",
                s.flag("acoustic.typing_guard"),
                known,
                |s, v| s.set_flag("acoustic.typing_guard", v),
            ),
            toggle(
                l,
                "speech-guard",
                "Speech & cough rejection",
                "Ignores sustained speech syllables and trailing spoken plosives",
                s.flag("acoustic.speech_guard"),
                known,
                |s, v| s.set_flag("acoustic.speech_guard", v),
            ),
            toggle(
                l,
                "builtin-detectors",
                "Built-in sound detectors",
                "Zero-shot click, pop, hiss and whistle detectors for sounds you haven't calibrated",
                s.flag("acoustic.builtin_detectors"),
                known,
                |s, v| s.set_flag("acoustic.builtin_detectors", v),
            ),
        ],
    ));
    page
}

fn acoustic_calibration_section(s: &State, known: bool) -> El {
    let l = &s.look;
    let live = s.acoustic();
    let daemon_up = s.live.is_some();
    let active_cal = live.and_then(|a| a.calibration.as_ref()).filter(|c| matches!(c.stage.as_str(), "warmup" | "recording"));
    let busy = active_cal.is_some();
    let can_start = daemon_up && known && !busy;

    let presets: [(&str, &str, &str); 4] = [
        ("click", "Tongue click", "Single & double click — record 10 crisp clicks"),
        ("pop", "Lip pop", "Media pause or scratchpad — record 10 clean pops"),
        ("keyboard", "Keyboard noise (reject)", "Type normally for 12 keys so keystrokes never trigger"),
        ("hiss", "Soft hiss (hold)", "Spatial clutch hold — record 8 short hiss bursts"),
    ];

    let mut rows = Vec::new();
    for (id, title, hint) in presets {
        rows.push(calibration_row(l, id, title, hint, live, active_cal, can_start));
    }
    if let Some(a) = live {
        for cls in &a.profile_classes {
            if !presets.iter().any(|(id, _, _)| *id == cls.name) {
                let title = human_sound_name(&cls.name);
                let hint = if cls.negative {
                    "Custom negative reject class"
                } else if cls.sustained {
                    "Custom sustained hold sound"
                } else {
                    "Custom discrete trigger sound"
                };
                rows.push(calibration_row(l, &cls.name, &title, hint, live, active_cal, can_start));
            }
        }
    }
    section(l, "calibration", "Calibration", rows)
}

fn calibration_row(
    l: &Look,
    sound_id: &str,
    title: &str,
    hint: &str,
    live: Option<&crate::model::Acoustic>,
    active_cal: Option<&crate::model::CalibrationStatus>,
    can_start: bool,
) -> El {
    let info = live.and_then(|a| a.class_info(sound_id));
    let trained = info.is_some()
        || live.is_some_and(|a| a.profile_sounds.iter().any(|p| p == sound_id));
    let is_this = active_cal.is_some_and(|c| c.sound == sound_id);

    let note = if is_this {
        let c = active_cal.unwrap();
        if c.stage == "warmup" {
            "Measuring room noise…".to_owned()
        } else {
            format!("Recording {}/{} — {}", c.collected, c.target, c.message)
        }
    } else if let Some(c) = info {
        format!("Calibrated · {} samples · {}% match · {hint}", c.sample_count, c.consistency_pct)
    } else if trained {
        format!("Calibrated · {hint}")
    } else {
        hint.to_owned()
    };

    let sound_owned = sound_id.to_owned();
    let sound_clear = sound_id.to_owned();
    let actions = if is_this {
        row().key("actions").py(4.0).child(button(l, "cancel", "Cancel", None, Tone::Danger, true, |s, _| {
            s.cancel_calibration();
        }))
    } else {
        let label = if trained { "Retrain" } else { "Train" };
        let train_btn = button(l, "train", label, None, Tone::Plain, can_start, move |s, _| {
            s.start_calibration(&sound_owned);
        });
        let clear_btn = trained.then(|| {
            icon_button(l, "clear", &format!("Clear {title}"), &icons::TRASH, can_start, move |s, _| {
                s.clear_calibration(&sound_clear);
            })
        });
        row().key("actions").gap(6.0).py(4.0).items_center().child(train_btn).children(clear_btn)
    };

    let left = col()
        .key("name")
        .grow(1.0)
        .min_w(156.0)
        .flex_basis(156.0)
        .pr(12.0)
        .py(8.0)
        .gap(1.0)
        .a11y_hidden()
        .child(text(title).key("title").font(BODY).color(l.ink).truncate())
        .child(text(note).key("note").font(NOTE).color(l.muted).wrap());

    row()
        .key(format!("cal-{sound_id}"))
        .min_h(36.0)
        .px(8.0)
        .gap(0.0)
        .flex_wrap()
        .items_center()
        .radius(8.0)
        .child(left)
        .child(actions)
}

fn acoustic_source(s: &State, on: bool) -> String {
    let saved = s.config.as_ref().and_then(|c| c.text("acoustic.device")).unwrap_or("auto");
    let wanted = if saved == "auto" { "system default mic (auto)" } else { saved };
    match s.acoustic().filter(|_| on).map(|a| a.source.as_str()) {
        None | Some("" | "none") => format!("None now. When it is on: {wanted}"),
        Some("external") => "External test injection".into(),
        Some(dev) => dev.into(),
    }
}

fn acoustic_triggers_list(s: &State) -> El {
    let l = &s.look;
    let known = s.config.is_some();
    let words = |key: &str| s.config.as_ref().and_then(|c| c.words(&format!("acoustic.desktop_bindings.{key}")));

    let dbl_choices = owned(&[
        ("next", "Next"),
        ("former", "Former"),
        ("prev", "Previous"),
        ("off", "Off"),
    ]);
    let dbl_cur = words("double_click").and_then(|w| match w.as_slice() {
        [] => Some("off".to_owned()),
        ["hyprctl", "dispatch", "workspace", "m+1"]
        | ["hyprctl", "dispatch", "hl.dsp.focus({ workspace = \"m+1\" })"] => Some("next".to_owned()),
        ["hyprctl", "dispatch", "workspace", "previous_per_monitor"]
        | ["hyprctl", "dispatch", "hl.dsp.focus({ workspace = \"previous_per_monitor\" })"] => {
            Some("former".to_owned())
        }
        ["hyprctl", "dispatch", "workspace", "m-1"]
        | ["hyprctl", "dispatch", "hl.dsp.focus({ workspace = \"m-1\" })"] => Some("prev".to_owned()),
        _ => None,
    });

    let pop_choices = owned(&[
        ("pause", "Pause"),
        ("play_pause", "Play / Pause"),
        ("scratchpad", "Scratchpad"),
        ("off", "Off"),
    ]);
    let pop_cur = words("pop").and_then(|w| match w.as_slice() {
        [] => Some("off".to_owned()),
        ["omarchy-shell", "-q", "media", "pause"] => Some("pause".to_owned()),
        ["omarchy-shell", "-q", "media", "playPause"] => Some("play_pause".to_owned()),
        ["hyprctl", "dispatch", "togglespecialworkspace", "scratchpad"]
        | ["hyprctl", "dispatch", "hl.dsp.workspace.toggle_special(\"scratchpad\")"] => {
            Some("scratchpad".to_owned())
        }
        _ => None,
    });

    let mut rows = vec![
        choice(
            l,
            "double-click-action",
            "Double tongue click",
            "Workspace switch on this monitor. Former flips cleanly back and forth between two workspaces.",
            &dbl_choices,
            dbl_cur.as_ref(),
            known,
            |s, v| s.set_text("acoustic.preset.double_click", v),
        ),
        choice(
            l,
            "pop-action",
            "Lip pop",
            "Pause-only avoids accidentally starting loud audio during a conversation.",
            &pop_choices,
            pop_cur.as_ref(),
            known,
            |s, v| s.set_text("acoustic.preset.pop", v),
        ),
    ];

    let single = match words("click") {
        None => "–".to_owned(),
        Some(w) if w.is_empty() => "Unbound (mouse & keyboard stay primary)".into(),
        Some(w) => w.join(" "),
    };
    rows.push(fact(l, "Single Tongue Click", single));

    if let Some(hiss) = words("hiss_start").filter(|w| !w.is_empty()) {
        rows.push(fact(l, "Soft Hiss Hold", hiss.join(" ")));
    }
    let title = match s.acoustic_mode() {
        Some(Mode::Desktop) | None => "Triggers",
        Some(_) => "Triggers in Desktop mode",
    };
    section(l, "triggers", title, rows)
}

pub fn desktop(s: &State) -> Vec<El> {
    let l = &s.look;
    let d = s.display.clone().unwrap_or_default();
    let on = d.connected;

    let scales = owned(&[("1", "1×"), ("1.25", "1.25×"), ("1.333", "1.33×"), ("1.5", "1.5×")]);
    let near = |v: &str| d.scale.is_some_and(|s| v.parse::<f64>().is_ok_and(|v| (v - s).abs() < 0.02));
    let scale = scales.iter().find(|(v, _)| on && near(v)).map(|(v, _)| v.clone());

    // A saved rate this mode doesn't have still says so, since it counts again in another mode.
    let saved = d.rate_pref.clone().filter(|_| on);
    let mut offered: Vec<String> = d.rates.iter().map(u32::to_string).collect();
    offered.extend(saved.clone().filter(|r| r != "max" && !offered.contains(r)));
    let names: Vec<String> = offered.iter().map(|r| format!("{r} Hz")).collect();
    let mut rates = vec![("max".to_owned(), "Fastest")];
    rates.extend(offered.iter().cloned().zip(names.iter().map(String::as_str)));

    let size = if on {
        let scale = d.scale.unwrap_or(1.0);
        format!("Room for {:.0} × {:.0} points", d.width as f64 / scale, d.height as f64 / scale)
    } else {
        "Needs the glasses connected".into()
    };
    let screens = section(
        l,
        "screens",
        "Screens",
        [
            toggle(
                l,
                "laptop",
                "Laptop screen",
                "Keep it on beside the glasses",
                is_on(&d.laptop),
                on,
                State::set_laptop_screen,
            ),
            toggle(
                l,
                "mirror",
                "Mirror",
                "Show the laptop's screen in the glasses",
                is_on(&d.mirror),
                on,
                State::set_mirror,
            ),
            toggle(
                l,
                "glasses-only",
                "Only the glasses",
                "Turn the laptop screen off when the glasses connect or go on",
                is_on(&d.auto),
                true,
                State::set_glasses_only,
            ),
            choice(l, "scale", "Scale", &size, &scales, scale.as_ref(), on, |s, v| s.set_scale(v)),
            choice(l, "rate", "Refresh rate", "", &rates, saved.as_ref(), on, |s, v| s.set_rate(v)),
        ],
    );
    vec![screens, depth(s)]
}

fn depth(s: &State) -> El {
    let l = &s.look;
    let flag = |key: &str| s.flag(&format!("parallax.{key}"));
    let open = flag("enabled") == Some(true);
    let style = s.config.as_ref().and_then(|c| c.text("parallax.style")).and_then(Style::named);
    let tracking = s.config.as_ref().and_then(|c| c.text("parallax.tracking")).map(str::to_owned);
    let feels = owned(&[("spring", "Springs back"), ("anchor", "Stays put")]);
    let speeds = [(0.25, "Calm"), (0.5, "Smooth"), (1.0, "Lively")];
    let speed = s.number("parallax.animation_speed");
    let strength = s.number("parallax.strength").map(|v| v as f32);

    let mut styles = row().key("styles").role("radiogroup").label("Background").focus_group().gap(8.0).px(8.0).py(6.0);
    for v in Style::ALL {
        styles = styles.child(style_tile(l, v, style == Some(v)));
    }

    let more = folded(
        "more",
        open,
        [
            styles,
            slider(
                l,
                "strength",
                "Amount",
                Range {
                    value: strength,
                    min: 0.2,
                    max: 2.0,
                    step: 0.1,
                    shown: strength.map(|v| format!("{v:.1}×")).unwrap_or_default(),
                    enabled: true,
                },
                |s, v, done| s.set_strength(v, done),
            ),
            choice(l, "tracking", "When you hold still", "", &feels, tracking.as_ref(), true, |s, v| {
                s.set_text("parallax.tracking", v)
            }),
            toggle(l, "animate", "Moving background", "", flag("animate"), true, |s, on| {
                s.set_flag("parallax.animate", on)
            }),
            folded(
                "speed-fold",
                flag("animate") == Some(true),
                [choice(l, "speed", "Speed", "", &speeds, speed.as_ref(), true, |s, v| {
                    s.set_number("parallax.animation_speed", *v)
                })],
            ),
            toggle(l, "shadows", "Window shadows", "They shift with your head", flag("tile_shadows"), true, |s, on| {
                s.set_flag("parallax.tile_shadows", on)
            }),
            toggle(
                l,
                "glass",
                "Floating windows",
                "Wider gaps, rounder corners and slightly clear windows while depth is on",
                flag("floating_glass"),
                true,
                |s, on| s.set_flag("parallax.floating_glass", on),
            ),
            toggle(
                l,
                "invert",
                "Reverse direction",
                "Like a floating picture instead of a window to look through",
                flag("invert"),
                true,
                |s, on| s.set_flag("parallax.invert", on),
            ),
        ],
    );
    let switch = toggle(
        l,
        "enabled",
        "Depth behind windows",
        "A background that moves with your head, on the glasses only",
        flag("enabled"),
        true,
        |s, on| s.set_flag("parallax.enabled", on),
    );
    section(l, "depth", "Depth", [switch, more])
}

fn style_tile(l: &Look, style: Style, is: bool) -> El {
    let ring = if is { l.accent } else { Color::TRANSPARENT };
    col()
        .key(style.id())
        .role("radio")
        .label(style.name())
        .checked(is)
        .focusable(true)
        .focus_selected(is)
        .grow(1.0)
        .min_w(0.0)
        .gap(5.0)
        .items_center()
        .on_press(move |s: &mut State| {
            if !is {
                s.set_text("parallax.style", style.id());
            }
        })
        .child(
            el().key("frame").w_full().h(62.0).radius(9.0).outline(2.0, 1.5, ring).child(
                el().key("clip")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .radius(9.0)
                    .clip_rounded(9.0)
                    .child(scenery::style_picture(l, style)),
            ),
        )
        .child(
            text(style.name())
                .key("name")
                .font(NOTE)
                .color(if is { l.ink } else { l.muted })
                .max_w_full()
                .align(rune::Align::Center)
                .wrap()
                .a11y_hidden(),
        )
}

fn field(l: &Look, key: &str, hint: &str, edit: &TextEdit, lens: fn(&mut State) -> &mut TextEdit) -> El {
    let input = TextInput::new(edit).label(hint).placeholder(hint).width(None).height(30.0);
    input.on_edit(lens).on_submit(|s: &mut State, _| s.save_new_profile()).build(&l.kit).key(key)
}

pub fn profiles(s: &State) -> Vec<El> {
    let l = &s.look;
    let named = !s.name.text.trim().is_empty();
    let save = section(
        l,
        "new",
        "Keep the current settings as a profile",
        [col()
            .key("form")
            .padding(6.0)
            .child(
                row()
                    .key("line")
                    .gap(6.0)
                    .items_center()
                    .child(field(l, "new-name", "Name", &s.name, |s| &mut s.name).grow(1.0).min_w(0.0))
                    .child(button(l, "save", "Save", Some(&icons::SAVE), Tone::Main, named, |s, _| {
                        s.save_new_profile()
                    })),
            )
            .child(folded(
                "note-fold",
                named,
                [col().key("below").pt(6.0).child(field(l, "new-note", "Note, if you like", &s.note, |s| &mut s.note))],
            ))],
    );

    let Some(p) = &s.profiles else { return vec![save] };
    if p.profiles.is_empty() {
        let note = "Set things up the way you like them, then save that here to come back to it in one click.";
        return vec![save, notice(l, "none", &icons::PROFILES, "No profiles yet", note, None)];
    }
    let list = col()
        .key("list")
        .gap(8.0)
        .children(p.profiles.iter().map(|(id, profile)| profile_card(s, id, profile, p.active.as_deref() == Some(id))));
    vec![save, list]
}

/// Facts in one line of text that only breaks between two of them.
fn told_together(facts: Vec<String>) -> String {
    let whole: Vec<String> = facts.iter().map(|f| f.replace(' ', "\u{a0}")).collect();
    whole.join("\u{a0}\u{a0}·\u{a0} ")
}

fn profile_card(s: &State, id: &str, p: &Profile, active: bool) -> El {
    let l = &s.look;
    let name = if p.name.is_empty() { id } else { &p.name };
    let with = |f: fn(&mut State, &str)| {
        let id = id.to_owned();
        move |s: &mut State, _: &mut rune::Tx| f(s, &id)
    };
    let mut head = row()
        .key("head")
        .gap(8.0)
        .items_center()
        .child(text(name.to_owned()).key("name").font(STRONG).color(l.ink).truncate());
    if active {
        head = head.child(
            row()
                .key("active")
                .h(18.0)
                .px(7.0)
                .gap(4.0)
                .items_center()
                .radius(6.0)
                .fill(l.accent.alpha(0.18))
                .child(icon(&icons::CHECK, 11.0).key("icon").color(l.accent))
                .child(text("Active").key("text").font(NOTE).color(l.ink)),
        );
    }
    let words = col()
        .key("words")
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(head)
        .children(
            (!p.description.is_empty())
                .then(|| text(p.description.clone()).key("note").font(BODY).color(l.muted).wrap()),
        )
        .child(text(told_together(p.summary())).key("summary").font(NOTE).color(l.muted).wrap());

    let asking = s.deleting.as_deref() == Some(id);
    let actions = if asking {
        row()
            .key("sure")
            .gap(6.0)
            .items_center()
            .child(button(l, "keep", "Keep", None, Tone::Plain, true, |s, _| s.deleting = None))
            .child(button(l, "delete-now", "Delete", None, Tone::Danger, true, with(State::delete_profile)))
    } else {
        row()
            .key("actions")
            .gap(2.0)
            .items_center()
            .child(icon_button(
                l,
                "delete",
                &format!("Delete {name}"),
                &icons::TRASH,
                true,
                with(|s, id| s.deleting = Some(id.into())),
            ))
            .child(icon_button(
                l,
                "update",
                &format!("Save the current settings into {name}"),
                &icons::SAVE,
                true,
                with(State::update_profile),
            ))
            .child(el().key("space").w(4.0))
            .child(button(
                l,
                "apply",
                if active { "Apply again" } else { "Apply" },
                None,
                Tone::Plain,
                true,
                with(State::apply_profile),
            ))
    };
    card(l)
        .key(format!("profile-{id}"))
        .role("group")
        .label(name.to_owned())
        .motion(GLIDE)
        .child(row().key("row").px(10.0).py(8.0).gap(12.0).items_center().child(words).child(actions))
}

pub fn automation(s: &State) -> Vec<El> {
    let l = &s.look;
    let row_for = |key: &'static str, title: &str, note: &str| {
        toggle(l, key, title, note, s.flag(key), true, move |s, on| s.set_flag(key, on))
    };
    let detecting = s.flag("worn.enabled") == Some(true);
    let senses = Sensitivity::ALL.map(|v| (v, v.name()));
    let sense = s.config.as_ref().and_then(|c| c.sensitivity());
    let delays = [(3.0, "3 s"), (5.0, "5 s"), (8.0, "8 s"), (10.0, "10 s"), (15.0, "15 s")];
    let delay = s.number("worn.off_delay_secs");
    let sense_note = match sense {
        Some(Sensitivity::Strict) => "Notices the smallest movement, for glasses that lie on a desk",
        Some(Sensitivity::Normal) => "Fits most chairs and desks",
        Some(Sensitivity::Reclined) => "For lying back and hardly moving. Waits 8 seconds.",
        None => "Set by hand in config.toml",
    };
    vec![
        section(
            l,
            "worn",
            "Noticing that you wear them",
            [
                row_for("worn.enabled", "Notice when the glasses go on and off", "By the small movements of your head"),
                folded(
                    "worn-more",
                    detecting,
                    [
                        choice(l, "sensitivity", "Sensitivity", sense_note, &senses, sense.as_ref(), true, |s, v| {
                            s.set_sensitivity(*v)
                        }),
                        choice(
                            l,
                            "delay",
                            "Wait before acting",
                            "How long they lie still first",
                            &delays,
                            delay.as_ref(),
                            true,
                            |s, v| s.set_number("worn.off_delay_secs", *v),
                        ),
                    ],
                ),
            ],
        ),
        section(
            l,
            "off",
            "When you take them off",
            [
                row_for("actions.on_take_off.lock_screen", "Lock the screen", ""),
                row_for("actions.on_take_off.pause_media", "Pause what is playing", ""),
                row_for("actions.on_take_off.laptop_screen_on", "Turn the laptop screen on", ""),
            ],
        ),
        section(
            l,
            "on",
            "While you wear them",
            [
                row_for(
                    "actions.on_put_on.laptop_screen_off_if_auto",
                    "Turn the laptop screen off",
                    "If “Only the glasses” is on and the screen isn't mirrored",
                ),
                row_for("idle.inhibit_while_worn", "Stay awake", "No screensaver or idle lock"),
                row_for("audio.follow_me", "Play sound in the glasses", "Leaves Bluetooth and headphones alone"),
                row_for("audio.switch_mic", "Use their microphone too", "Off keeps the laptop's own"),
            ],
        ),
        section(
            l,
            "access",
            "Access",
            [row_for(
                "glasses_control.enabled",
                "Allow changing the glasses",
                "Picture, screen and sleep settings only. Firmware, storage and power can never be touched.",
            )],
        ),
    ]
}

pub fn sensors(s: &State, width: f32) -> Vec<El> {
    let l = &s.look;
    let live = s.live.clone().unwrap_or_default();
    let pose = live.pose.as_ref().filter(|_| live.connected);
    if !live.connected && !s.plugged_in() {
        if s.live.is_none() {
            return vec![daemon_missing(l)];
        }
        let note = "Plug them in to see how they move and how they are doing.";
        return vec![notice(l, "unplugged", &icons::PLUG, "The glasses aren't connected", note, None)];
    }

    let buttons = row()
        .key("buttons")
        .gap(6.0)
        .child(button(l, "center", "Recenter", Some(&icons::RECENTER), Tone::Plain, live.connected, |s, _| {
            s.recenter()
        }))
        .child(button(l, "calibrate", "Calibrate", None, Tone::Plain, live.connected, |s, _| s.recalibrate()));
    let told = col().key("angles").min_w(0.0).gap(12.0).child(angles(l, pose)).child(buttons);
    let head = card(l).key("head").child(if width > 460.0 {
        row().key("both").padding(8.0).gap(20.0).items_center().child(scenery::horizon(l, pose)).child(told.grow(1.0))
    } else {
        col().key("both").padding(8.0).gap(14.0).items_center().child(scenery::horizon(l, pose)).child(told.w_full())
    });

    let mut page = vec![head, motion(s)];
    let (readings, device) = facts(s);
    let readings = section(l, "readings", "Readings", readings);
    let device = section(l, "device", "Device", device);
    if width > 560.0 {
        let half = |e: El| e.grow(1.0).flex_basis(0.0).min_w(0.0);
        page.push(row().key("facts").gap(12.0).items_start().child(half(readings)).child(half(device)));
    } else {
        page.extend([readings, device]);
    }
    page
}

fn angles(l: &Look, pose: Option<&Pose>) -> El {
    let (a, r) = pose.map(|p| (p.euler_deg, p.relative_deg)).unwrap_or_default();
    let cell = |key: &str, words: String, style, color| {
        text(words).key(key).font(digits(style)).color(color).w(84.0).align(rune::Align::End)
    };
    let line = |name: &'static str, now: f64, since: f64| {
        let show = |v: f64| if pose.is_some() { format!("{v:+.1}°") } else { "–".into() };
        row()
            .key(name)
            .h(26.0)
            .items_center()
            .child(text(name).key("name").font(BODY).color(l.muted).grow(1.0))
            .child(cell("now", show(now), STRONG, l.ink))
            .child(cell("since", show(since), LABEL, l.muted))
    };
    col()
        .key("table")
        .child(
            row()
                .key("heads")
                .h(18.0)
                .child(el().key("space").grow(1.0))
                .child(cell("now", "Now".into(), NOTE, l.muted))
                .child(cell("since", "From center".into(), NOTE, l.muted)),
        )
        .child(line("Yaw", a.yaw, r.yaw))
        .child(line("Pitch", a.pitch, r.pitch))
        .child(line("Roll", a.roll, r.roll))
}

/// How much the glasses move, against what counts as lying still.
fn motion(s: &State) -> El {
    let l = &s.look;
    let m = s.live.as_ref().and_then(|v| v.worn.motion.clone()).unwrap_or_default();
    let still = s.number("worn.still_gyro_rms").unwrap_or(0.0022);
    // The small values are the ones that matter.
    let share = |v: f64| ((v / 0.05).clamp(0.0, 1.0).sqrt()) as f32;
    let moving = m.gyro_rms >= still;
    let verdict = match s.live.as_ref().map(|v| v.worn.state.as_str()) {
        Some("worn") => "Worn",
        Some("not_worn") => "Not worn",
        _ => "Not sure yet",
    };
    let how = if moving { "moving".into() } else { format!("still for {:.0} s", m.still_secs) };
    let meter = el()
        .key("meter")
        .role("meter")
        .label("Movement")
        .h(8.0)
        .radius(4.0)
        .fill(l.well)
        .motion(rune::Spring::new(0.14, 0.0))
        .child(el().key("level").h(8.0).w_frac(share(m.gyro_rms).max(0.012)).radius(4.0).fill(if moving {
            l.good
        } else {
            l.muted
        }))
        .child(
            el().key("still")
                .pin_frac(Some(share(still)), None, None, None)
                .top_frac(-0.5)
                .size(2.0, 16.0)
                .radius(1.0)
                .fill(l.warn),
        );
    section(
        l,
        "motion",
        "Movement",
        [col()
            .key("body")
            .px(8.0)
            .pt(8.0)
            .pb(10.0)
            .gap(12.0)
            .child(
                row()
                    .key("words")
                    .h(CONTROL - 8.0)
                    .items_center()
                    .justify_between()
                    .child(text(verdict).key("verdict").font(STRONG).color(l.ink))
                    .child(text(how).key("how").font(digits(LABEL)).color(l.muted)),
            )
            .child(meter)
            .child(
                text("Left of the mark counts as lying still. How far right it sits is the sensitivity under Automation.")
                    .key("note")
                    .font(NOTE)
                    .color(l.muted)
                    .wrap(),
            )],
    )
}

fn facts(s: &State) -> (Vec<El>, Vec<El>) {
    let l = &s.look;
    let live = s.live.clone().unwrap_or_default();
    let m = live.worn.motion.unwrap_or_default();
    let d = live.device.unwrap_or_default();
    let g = s.glasses.clone().unwrap_or_default();
    let told = |v: Option<String>| v.filter(|v| !v.is_empty()).unwrap_or_else(|| "–".into());
    let degrees = |v: Option<f64>| told(v.map(|v| format!("{v:.0} °C")));
    let calibrated = live.pose.as_ref().map(|p| if p.calibrated { "Done" } else { "Under way" }.to_owned());
    let sound = g.audio_protocol.map(|a| match g.amp_volume_pct {
        Some(v) => format!("{a}, {v:.0}%"),
        None => a,
    });
    let badge = d.badge();
    let hid = d.transport.as_deref() == Some("usb_hid");
    let link = d.interface.map(|i| match &d.peer {
        Some(p) => format!("{i}, {p}"),
        None => i,
    });
    let mut readings = vec![
        fact(l, "Gyro", format!("{:.4} rad/s", m.gyro_rms)),
        fact(l, "Gyro, unfiltered", format!("{:.4} rad/s", m.raw_gyro_rms)),
        fact(l, "Acceleration", format!("{:.3} m/s²", m.accel_std)),
        fact(l, "Swing", format!("{:.2}°", m.angle_excursion_deg)),
        fact(l, "Upside down", if m.upside_down { "Yes" } else { "No" }),
        fact(l, "Sensor rate", told(d.imu_hz.map(|v| format!("{v:.0} Hz")))),
        fact(l, "Sensor", degrees(live.pose.as_ref().and_then(|p| p.temperature_c))),
        fact(l, "Calibration", told(calibrated)),
    ];
    // Glasses on USB HID have another one, which tells nothing.
    if !hid {
        readings.push(fact(l, "X1 chip", degrees(g.chip_temp_c)));
    }
    let mut device = vec![fact(l, "Model", super::product(s))];
    device.extend(badge.map(|b| fact(l, "Driver", b)));
    device.extend([
        fact(l, "Serial", told(g.serial_id)),
        fact(l, "Hardware", told(g.hw_version)),
        fact(l, "Firmware", told(g.sw_version)),
        fact(l, "System", told(g.system_version)),
        fact(l, "DSP", told(g.dsp_version)),
        fact(l, "Sound", told(sound)),
        fact(l, "Link", told(link)),
        fact(l, "Worn", format!("{:.0}% sure, by {}", live.worn.confidence * 100.0, live.worn.source)),
    ]);
    (readings, device)
}
