//! Presses the real controls and looks at the commands that would have run.

use std::time::Duration;

use rune::{Env, Key, KeyEvent, Mods, Runtime};

use serde_json::json;

use crate::model::{Glasses, Hands};
use crate::state::{Out, State, Tab};
use crate::system::{Answer, GLIDE, REPLUG, Source};
use crate::ui::joints;
use crate::{app, scenes};

const WINDOW: (f32, f32) = (820.0, 1400.0);

fn panel(s: State) -> Runtime<State> {
    sized(s, WINDOW)
}

fn sized(s: State, size: (f32, f32)) -> Runtime<State> {
    let mut rt = app().headless_runtime(size, Env::new(true, 1.0));
    rt.state = s;
    rt.frame(0.1);
    rt
}

/// The commands since the last time this was asked.
fn sent(rt: &mut Runtime<State>) -> Vec<String> {
    let Out::Kept(kept) = &mut rt.state.out else { panic!("a test must not run commands") };
    kept.drain(..).map(|c| format!("{} {}", c.program, c.args.join(" "))).collect()
}

fn key(rt: &mut Runtime<State>, key: Key) {
    let ctrl = matches!(key, Key::Command(_));
    rt.key(KeyEvent { key, mods: Mods { cmd: ctrl, ctrl, ..Mods::default() } });
    rt.frame(0.1);
}

#[test]
fn each_control_sends_its_command() {
    let glasses = [
        ("lenses", "radio", "Theater", "holos glasses set dimmer theater"),
        ("page/screen", "switch", "UltraWide", "holos glasses set ultrawide on"),
        ("page/screen", "switch", "Stabilizer", "holos glasses set stabilizer off"),
        ("input", "radio", "3D side by side", "holos glasses set mode-3d on"),
        ("off-after", "radio", "Never", "holos glasses set auto-shutdown never"),
        ("off-after", "radio", "30 s", "holos glasses set auto-shutdown 30s"),
        ("power", "switch", "Sleep when taken off", "holos glasses set proximity-sleep off"),
        ("actions", "button", "Recenter", "holos glasses recenter"),
    ];
    let desktop = [
        ("screens", "switch", "Laptop screen", "holos-display laptop on"),
        ("screens", "switch", "Mirror", "holos-display mirror on"),
        ("screens", "switch", "Only the glasses", "holos-display auto off"),
        ("scale", "radio", "1.33×", "holos-display scale 1.333"),
        ("rate", "radio", "90 Hz", "holos-display rate 90"),
        ("styles", "radio", "Cyber Horizon", "holos config set parallax.style cyber_grid"),
        ("tracking", "radio", "Stays put", "holos config set parallax.tracking anchor"),
        ("speed", "radio", "Lively", "holos config set parallax.animation_speed 1"),
        ("depth", "switch", "Moving background", "holos config set parallax.animate false"),
        ("depth", "switch", "Window shadows", "holos config set parallax.tile_shadows false"),
        ("depth", "switch", "Floating windows", "holos config set parallax.floating_glass true"),
        ("depth", "switch", "Reverse direction", "holos config set parallax.invert true"),
        ("depth", "switch", "Depth behind windows", "holos config set parallax.enabled false"),
    ];
    let automation = [
        ("sensitivity", "radio", "Reclined", "holos config set worn.preset reclined"),
        ("delay", "radio", "10 s", "holos config set worn.off_delay_secs 10"),
        ("off", "switch", "Lock the screen", "holos config set actions.on_take_off.lock_screen false"),
        ("off", "switch", "Pause what is playing", "holos config set actions.on_take_off.pause_media false"),
        ("off", "switch", "Turn the laptop screen on", "holos config set actions.on_take_off.laptop_screen_on false"),
        (
            "on",
            "switch",
            "Turn the laptop screen off",
            "holos config set actions.on_put_on.laptop_screen_off_if_auto false",
        ),
        ("on", "switch", "Stay awake", "holos config set idle.inhibit_while_worn false"),
        ("on", "switch", "Play sound in the glasses", "holos config set audio.follow_me false"),
        ("on", "switch", "Use their microphone too", "holos config set audio.switch_mic true"),
        ("worn", "switch", "Notice when the glasses go on and off", "holos config set worn.enabled false"),
        ("access", "switch", "Allow changing the glasses", "holos config set glasses_control.enabled false"),
    ];
    let sensors = [
        ("head", "button", "Recenter", "holos glasses recenter"),
        ("head", "button", "Calibrate", "holos recalibrate"),
    ];
    let pages: [(Tab, &[(&str, &str, &str, &str)]); 4] =
        [(Tab::Glasses, &glasses), (Tab::Desktop, &desktop), (Tab::Automation, &automation), (Tab::Sensors, &sensors)];
    for (tab, controls) in pages {
        let mut rt = panel(scenes::worn(tab));
        for (within, role, name, command) in controls {
            rt.click_by_role_in(within, role, name);
            assert_eq!(sent(&mut rt), [*command], "{name}");
        }
    }
}

#[test]
fn what_is_chosen_already_is_not_sent_again() {
    let mut rt = panel(scenes::worn(Tab::Glasses));
    rt.click_by_role_in("lenses", "radio", "Shade");
    rt.click_by_role_in("input", "radio", "2D");
    assert!(sent(&mut rt).is_empty());
}

#[test]
fn nothing_in_the_glasses_can_be_changed_out_of_reach() {
    let mut locked = scenes::worn(Tab::Glasses);
    locked.config.as_mut().unwrap().assume("glasses_control.enabled", false);
    for s in [scenes::unplugged(Tab::Glasses), locked] {
        let mut rt = panel(s);
        for (role, name) in
            [("switch", "UltraWide"), ("switch", "Stabilizer"), ("radio", "Theater"), ("radio", "Never")]
        {
            let _ = rt.try_click_by_role_in("page", role, name);
        }
        for slider in ["brightness", "color"] {
            let (x, y) = rt.find(&format!("{slider}/track")).unwrap();
            drag(&mut rt, (x, y), (x + 60.0, y));
        }
        assert!(sent(&mut rt).is_empty());
    }
}

#[test]
fn a_locked_panel_can_be_unlocked_on_the_spot() {
    let mut s = scenes::worn(Tab::Glasses);
    s.config.as_mut().unwrap().assume("glasses_control.enabled", false);
    let mut rt = panel(s);
    rt.click_by_role("button", "Allow");
    assert_eq!(sent(&mut rt), ["holos config set glasses_control.enabled true"]);
    rt.click_by_role("radio", "Theater");
    assert_eq!(sent(&mut rt), ["holos glasses set dimmer theater"]);
}

fn drag(rt: &mut Runtime<State>, from: (f32, f32), to: (f32, f32)) {
    rt.pointer_down(from.0, from.1);
    rt.frame(0.05);
    for i in 1..=10 {
        let t = i as f32 / 10.0;
        rt.pointer_move(from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
        rt.frame(0.05);
    }
    rt.pointer_up(to.0, to.1);
    rt.frame(0.05);
}

#[test]
fn the_screen_moves_once_a_drag_is_over() {
    let mut rt = panel(scenes::worn(Tab::Glasses));
    for (slider, to) in [("size", "size 1"), ("distance", "distance 7.")] {
        let (x, y) = rt.find(&format!("{slider}/track")).unwrap();
        drag(&mut rt, (x, y), (x + 60.0, y));
        let commands = sent(&mut rt);
        assert_eq!(commands.len(), 1, "{commands:?}");
        assert!(commands[0].starts_with(&format!("holos glasses set {to}")), "{commands:?}");
    }
    let g = rt.state.glasses.as_ref().unwrap();
    assert!(g.screen_size_pct.is_some_and(|p| (106..=130).contains(&p)), "{:?}", g.screen_size_pct);
}

#[test]
fn brightness_follows_the_hand() {
    let mut rt = panel(scenes::worn(Tab::Glasses));
    let (x, y) = rt.find("brightness/track").unwrap();
    drag(&mut rt, (x, y), (x - 150.0, y));
    let commands = sent(&mut rt);
    assert!(commands.len() > 2, "{commands:?}");
    assert!(commands.iter().all(|c| c.starts_with("holos glasses set brightness ")), "{commands:?}");
    let last = rt.state.glasses.as_ref().unwrap().brightness.unwrap();
    assert_eq!(commands.last().unwrap(), &format!("holos glasses set brightness {last}"));
}

#[test]
fn how_long_the_glasses_need_depends_on_what_changes() {
    let mut rt = panel(scenes::worn(Tab::Glasses));
    rt.state.set_screen_size(110, true);
    rt.state.set_3d(true);
    rt.state.set_dimmer("clear");
    let Out::Kept(kept) = &rt.state.out else { unreachable!() };
    assert_eq!(kept.iter().map(|c| c.settles).collect::<Vec<_>>(), [GLIDE, REPLUG, Duration::ZERO]);
    assert_eq!(rt.state.replugging, 1);
}

#[test]
fn a_profile_is_saved_with_its_note() {
    let mut rt = panel(scenes::worn(Tab::Profiles));
    rt.click("new-name");
    for c in "Night train".chars() {
        key(&mut rt, Key::Text(c.into()));
    }
    rt.click("new-note");
    key(&mut rt, Key::Text("Dim".into()));
    key(&mut rt, Key::Enter);
    assert_eq!(sent(&mut rt), ["holos profile save Night train --description Dim"]);
    assert!(rt.state.name.text.is_empty() && rt.state.note.text.is_empty());
}

#[test]
fn profiles_are_applied_updated_and_deleted() {
    let mut rt = panel(scenes::worn(Tab::Profiles));
    rt.click_by_role_in("profile-current", "button", "Apply");
    assert_eq!(sent(&mut rt), ["holos profile apply current"]);
    assert_eq!(rt.state.profiles.as_ref().unwrap().active.as_deref(), Some("current"));

    rt.click_by_role_in("profile-current", "button", "Save the current settings into Current");
    assert_eq!(sent(&mut rt), ["holos profile save Current --description Default live XREAL 1S settings --id current"]);

    // Deleting takes a second click, and Escape is a no.
    rt.click_by_role("button", "Delete Current");
    assert!(sent(&mut rt).is_empty());
    key(&mut rt, Key::Escape);
    assert!(rt.state.deleting.is_none());
    rt.click_by_role("button", "Delete Current");
    rt.click_by_role("button", "Delete");
    assert_eq!(sent(&mut rt), ["holos profile delete current"]);
    assert!(rt.find("profile-current").is_none());
}

#[test]
fn a_command_that_failed_puts_the_control_back() {
    let mut rt = panel(scenes::worn(Tab::Glasses));
    let before: Glasses = rt.state.glasses.clone().unwrap();
    rt.click_by_role("radio", "Theater");
    assert_ne!(rt.state.glasses.as_ref(), Some(&before));
    let Out::Kept(kept) = &rt.state.out else { unreachable!() };
    assert!(kept[0].reads.contains(&Source::Glasses));
    assert!(rt.state.learn(Answer::Glasses(before)));
    rt.frame(1.0);
    assert!(rt.find_by_role("radio", "Shade").is_ok());
}

#[test]
fn keys_switch_pages() {
    let mut rt = panel(scenes::worn(Tab::Glasses));
    for (digit, tab) in ['2', '3', '4', '5', '6', '7', '1'].into_iter().zip([
        Tab::Hands,
        Tab::Acoustic,
        Tab::Desktop,
        Tab::Profiles,
        Tab::Automation,
        Tab::Sensors,
        Tab::Glasses,
    ]) {
        key(&mut rt, Key::Command(digit));
        assert_eq!(rt.state.tab, tab);
    }
    key(&mut rt, Key::Command('8'));
    assert_eq!(rt.state.tab, Tab::Glasses);
    rt.click_by_role("tab", "Sensors");
    assert_eq!(rt.state.tab, Tab::Sensors);
}

/// In every scene: nothing sticks out of the page, and what a setting is called and does is there in full.
fn every_scene_fits(size: (f32, f32)) {
    for (name, set) in scenes::ALL {
        let mut s = scenes::blank();
        set(&mut s);
        let mut rt = sized(s, size);
        rt.frame(1.0);
        let sheet =
            rt.elements().into_iter().find(|e| e.key.as_deref() == Some("sheet")).expect("there is a page").rect;
        for e in rt.elements() {
            let at = format!("{} in {name} at {size:?}", e.path);
            let picture = e.path.contains("/view/") || e.path.contains("/disc/");
            if e.path.contains("/page/") && !picture {
                let (left, right) = (e.rect[0], e.rect[0] + e.rect[2]);
                assert!(left >= sheet[0] && right <= sheet[0] + sheet[2] + 0.5, "{at} sticks out: {:?}", e.rect);
            }
            // What a setting is called and does must be there in full.
            let is_name = matches!(e.key.as_deref(), Some("title" | "note" | "words"));
            assert!(!(is_name && e.text_cut), "{at} is cut: {:?}", e.text);
        }
    }
}

#[test]
fn every_scene_fits_the_smallest_window() {
    every_scene_fits((480.0, 420.0));
}

#[test]
fn every_scene_fits_where_the_sidebar_opens() {
    every_scene_fits((640.0, 480.0));
}

#[test]
fn every_scene_fits_the_first_window() {
    every_scene_fits((820.0, 740.0));
}

#[test]
fn every_scene_fits_a_whole_screen() {
    every_scene_fits((1512.0, 940.0));
}

fn focused(rt: &Runtime<State>) -> Option<String> {
    rt.elements().into_iter().find(|e| e.focused).and_then(|e| e.key)
}

#[test]
fn a_choice_is_made_from_the_keyboard() {
    let mut rt = panel(scenes::worn(Tab::Glasses));
    while focused(&rt).as_deref() != Some("Shade") {
        key(&mut rt, Key::Tab);
        assert_ne!(focused(&rt).as_deref(), Some("Clear"), "Tab goes to the chosen one");
    }
    key(&mut rt, Key::Right);
    assert_eq!(sent(&mut rt), ["holos glasses set dimmer theater"]);
}

#[test]
fn focus_does_not_jump_when_the_page_changes() {
    let mut rt = panel(scenes::worn(Tab::Glasses));
    rt.focus_by_role("switch", "UltraWide");
    key(&mut rt, Key::Command('2'));
    assert_eq!(focused(&rt), None);
}

#[test]
fn hands_are_set_up_with_or_without_glasses() {
    let controls = [
        ("tracking", "switch", "Camera hand tracking", "holos hands on --save"),
        ("tracking", "switch", "Camera hand tracking", "holos hands off --save"),
        ("mode", "radio", "Spatial", "holos hands mode spatial --save"),
        ("mode", "radio", "Passthrough", "holos hands mode passthrough --save"),
        ("mode", "radio", "Desktop", "holos hands mode desktop --save"),
        ("dial", "radio", "Volume", "holos config set hands.desktop_bindings.wrist_dial volume"),
        ("dial", "radio", "Brightness", "holos config set hands.desktop_bindings.wrist_dial brightness"),
        ("dial", "radio", "Off", "holos config set hands.desktop_bindings.wrist_dial none"),
        ("dial", "radio", "Auto", "holos config set hands.desktop_bindings.wrist_dial auto"),
        ("fps", "radio", "15 Hz", "holos config set hands.target_fps 15"),
        ("fps", "radio", "30 Hz", "holos config set hands.target_fps 30"),
    ];
    for s in [scenes::worn(Tab::Hands), scenes::unplugged(Tab::Hands)] {
        let mut rt = panel(s);
        for (within, role, name, command) in controls {
            rt.click_by_role_in(within, role, name);
            assert_eq!(sent(&mut rt), [command], "{name}");
        }
    }
}

#[test]
fn the_guard_and_the_pinch_are_saved_once_a_drag_is_over() {
    let mut rt = panel(scenes::unplugged(Tab::Hands));
    for (slider, key, range) in
        [("guard-zone", "hands.keyboard_guard_y", 0.65..=0.87), ("pinch", "hands.pinch_engage_ratio", 0.30..=0.44)]
    {
        let (x, y) = rt.find(&format!("{slider}/track")).unwrap();
        drag(&mut rt, (x, y), (x - 60.0, y));
        let value = rt.state.number(key).unwrap();
        assert!(range.contains(&value), "{key} {value}");
        assert_eq!(sent(&mut rt), [format!("holos config set {key} {value}")]);
        assert!(value.to_string().len() <= 4, "{value} is in hundredths");
    }
}

/// The hands page while the daemon says `hands`, without glasses.
fn seeing(hands: Hands) -> Runtime<State> {
    panel(scenes::with_hands(scenes::unplugged(Tab::Hands), hands))
}

/// What the view of the hands is called, for who can't see it.
fn view_says(rt: &Runtime<State>, words: &str) {
    assert!(rt.find_by_role("img", words).is_ok(), "the view should say {words:?}");
}

#[test]
fn the_view_shows_the_joints_and_the_gesture() {
    let mut rt = seeing(scenes::pinching());
    view_says(&rt, "One hand: Pinch Drag");
    for part in ["hand-1", "guard", "gesture", "status"] {
        assert!(rt.find(&format!("hands-view/{part}")).is_some(), "{part}");
    }
    assert!(rt.find("hands-view/empty").is_none() && rt.find("hands-view/cursor").is_none());

    // The next state comes in, with the page open.
    let mut live = rt.state.live.clone().unwrap();
    live.hands = Some(scenes::pointing());
    let next = live.clone();
    rt.update(|s, _| assert!(s.hear(Some(next))));
    rt.frame(0.1);
    view_says(&rt, "One hand: Point Dwell");
    assert!(rt.find("hands-view/cursor").is_some());

    live.hands = Some(scenes::zooming());
    rt.update(|s, _| assert!(s.hear(Some(live))));
    rt.frame(0.1);
    view_says(&rt, "2 hands: Two-Hand Zoom");
    assert!(rt.find("hands-view/hand-2").is_some());
    assert!(rt.find("hands-view/guard").is_none(), "only typing on the desktop needs it");
}

#[test]
fn joints_keep_their_place_in_the_picture() {
    let mut hand = scenes::pinching().hands.remove(0);
    // Twice as wide as high: the 4:3 picture is in the middle.
    let at = joints(&hand, [600.0, 300.0], 0.0).unwrap();
    for (joint, [x, y, _]) in at.iter().zip(&hand.landmarks) {
        assert!((joint[0] - (100.0 + x * 400.0)).abs() < 0.01 && (joint[1] - y * 300.0).abs() < 0.01, "{joint:?}");
    }
    hand.landmarks[8] = [1.7, -0.4, 0.0];
    assert_eq!(joints(&hand, [600.0, 300.0], 0.0).unwrap()[8], [500.0, 0.0], "never outside it");
    let narrow = joints(&hand, [320., 300.], 16. / 9.).unwrap();
    assert_eq!(narrow[8], [320., 60.]);
    hand.landmarks.pop();
    assert_eq!(joints(&hand, [600.0, 300.0], 0.0), None);
    // A hand that can't be drawn doesn't take the page with it.
    view_says(&seeing(Hands { hands: vec![hand], ..scenes::camera(json!({})) }), "One hand");
}

#[test]
fn an_empty_view_says_why() {
    view_says(&panel(scenes::unplugged(Tab::Hands)), "Camera off · Private");
    view_says(&seeing(scenes::camera(json!({}))), "Raise a hand above the keyboard guard");
    view_says(&seeing(scenes::camera(json!({"mode": "spatial"}))), "Raise a hand in front of the camera");
    view_says(&seeing(scenes::camera(json!({"active": false}))), "Starting the camera");
    let mut broken = seeing(scenes::camera(json!({"error": "No camera at /dev/video0"})));
    view_says(&broken, "The camera isn't running");
    broken.click_by_role("switch", "Camera hand tracking");
    broken.frame(0.1);
    view_says(&broken, "Camera off · Private");

    // Whatever is saved, there is no camera without the daemon.
    let mut s = scenes::with_hands(scenes::unplugged(Tab::Hands), scenes::pinching());
    s.live = None;
    view_says(&panel(s), "Camera off · Private");
}

#[test]
fn the_camera_switch_follows_the_daemon() {
    let mut s = scenes::unplugged(Tab::Glasses);
    let off = s.live.clone();
    let mut on = off.clone().unwrap();
    on.hands = Some(scenes::camera(json!({})));

    // Turned on elsewhere, and not saved: it is on all the same.
    assert!(s.hear(Some(on.clone())), "the sidebar shows it on every page");
    assert_eq!((s.flag("hands.enabled"), s.camera_on()), (Some(false), Some(true)));
    assert!(!s.hear(Some(on.clone())), "nothing new");

    // Turned off here: what the daemon said just before doesn't turn it on again.
    s.set_camera(false);
    s.hear(Some(on.clone()));
    assert_eq!(s.camera_on(), Some(false));
    s.hear(off);
    assert_eq!(s.camera_on(), Some(false));
    // But once it has followed, it is believed again.
    s.hear(Some(on));
    assert_eq!(s.camera_on(), Some(true));
}

#[test]
fn only_pages_that_show_hands_follow_every_move() {
    let mut moved = scenes::pinching();
    moved.hands[0].landmarks[8][0] += 0.01;
    for (tab, follows) in [(Tab::Hands, true), (Tab::Sensors, true), (Tab::Glasses, false), (Tab::Desktop, false)] {
        let mut s = scenes::with_hands(scenes::unplugged(tab), scenes::pinching());
        let mut live = s.live.clone().unwrap();
        live.hands = Some(moved.clone());
        assert_eq!(s.hear(Some(live)), follows, "{tab:?}");
    }
}

#[test]
fn model_setup_leaves_camera_ownership_with_the_daemon() {
    let mut rt = seeing(scenes::camera(json!({"active": false, "models_ready": false, "error": "no models"})));
    rt.click_by_role("button", "Download Models (~8 MB)");
    let Out::Kept(kept) = &rt.state.out else { unreachable!() };
    assert!(kept[0].aside, "nothing waits for it");
    assert_eq!(sent(&mut rt), ["holos hands setup"]);
    rt.frame(0.1);
    let _ = rt.try_click_by_role_in("models", "button", "Downloading…");
    assert!(sent(&mut rt).is_empty());

    rt.update(|s, tx| assert!(s.models_came(Err("no network".into()), tx)));
    assert!(rt.state.toast.as_ref().is_some_and(|t| t.error) && !rt.state.downloading);
    assert!(sent(&mut rt).is_empty());

    rt.update(|s, tx| assert!(s.models_came(Ok(()), tx)));
    assert_eq!(rt.state.toast.as_ref().unwrap().text, "Hand models installed");
    assert!(sent(&mut rt).is_empty());

    // It isn't turned on by a download.
    let mut rt = panel(scenes::unplugged(Tab::Hands));
    rt.update(|s, tx| assert!(s.models_came(Ok(()), tx)));
    assert!(sent(&mut rt).is_empty());
}

/// The words in the sidebar: what it is about, and how that is.
fn identity(s: State) -> String {
    let rt = panel(s);
    let said = rt.elements().into_iter().filter(|e| e.path.contains("/identity/")).filter_map(|e| e.text);
    said.collect::<Vec<_>>().join(": ")
}

#[test]
fn holos_is_itself_without_glasses() {
    let tab = Tab::Glasses;
    assert_eq!(identity(scenes::unplugged(tab)), "Holos: Standalone");
    assert_eq!(identity(scenes::with_hands(scenes::unplugged(tab), scenes::pointing())), "Holos: Hands active");
    let sleeping = scenes::camera(json!({"sleeping": true}));
    assert_eq!(identity(scenes::with_hands(scenes::unplugged(tab), sleeping)), "Holos: Hands idle");
    let starting = scenes::camera(json!({"active": false}));
    assert_eq!(identity(scenes::with_hands(scenes::unplugged(tab), starting)), "Holos: Hands starting");
    let broken = scenes::camera(json!({"error": "no camera"}));
    assert_eq!(identity(scenes::with_hands(scenes::unplugged(tab), broken)), "Holos: Hands not working");
    let mut old = scenes::unplugged(tab);
    old.live.as_mut().unwrap().hands = None;
    old.live.as_mut().unwrap().acoustic = None;
    old.config = None;
    assert_eq!(identity(old), "Holos: Not connected");
    assert_eq!(
        identity(scenes::with_acoustic(scenes::unplugged(tab), scenes::mic(json!({})))),
        "Holos: Acoustic active"
    );
    let mut stopped = scenes::unplugged(tab);
    stopped.live = None;
    assert_eq!(identity(stopped), "Holos: Daemon not running");

    assert_eq!(identity(scenes::with_hands(scenes::worn(tab), scenes::pinching())), "XREAL 1S: Worn");
    assert_eq!(identity(scenes::viture(tab)), "VITURE Pro: Worn");
}

#[test]
fn glasses_show_only_what_they_can_do() {
    let mut rt = panel(scenes::viture(Tab::Glasses));
    let shown = |rt: &Runtime<State>, key: &str| rt.find(key).is_some();
    for key in ["lenses", "input", "less", "badge"] {
        assert!(shown(&rt, key), "{key}");
    }
    for key in ["brightness", "color", "size", "distance", "ultrawide", "stabilizer", "power"] {
        assert!(!shown(&rt, key), "{key}");
    }
    rt.click_by_role_in("actions", "button", "Recenter");
    assert_eq!(sent(&mut rt), ["holos recenter"], "the daemon does it, as these glasses can't");

    let rt = panel(scenes::worn(Tab::Glasses));
    assert!(shown(&rt, "brightness") && shown(&rt, "power") && shown(&rt, "badge") && !shown(&rt, "less"));
}

#[test]
fn firmware_card_checks_updates_and_gates_preparation_on_preflight_and_ack() {
    // 1. Default worn 1S card triggers explicit read-only update check
    let mut rt = panel(scenes::worn(Tab::Glasses));
    rt.click_by_role_in("firmware", "button", "Check updates");
    assert_eq!(sent(&mut rt), ["holos firmware check --json"]);

    // 2. Update available card opens review and runs preflight
    let mut rt = panel(scenes::fw_available());
    rt.click_by_role_in("firmware", "button", "Review update");
    assert!(rt.state.fw_open);
    assert_eq!(sent(&mut rt), ["holos firmware preflight --json"]);

    // 3. Blocked preflight disables Prepare update even if risk is acknowledged, and offers inline laptop fix
    let mut rt = panel(scenes::fw_review_blocked());
    rt.click_by_role_in("fw-recovery", "switch", "Acknowledge recovery & compatibility risk");
    let _ = rt.try_click_by_role_in("fw-review-actions", "button", "Prepare update");
    assert!(sent(&mut rt).is_empty(), "blocked preflight must keep Prepare disabled");
    rt.click_by_role_in("fw-preflight", "button", "Turn on laptop display");
    assert_eq!(sent(&mut rt), ["holos-display laptop on"]);

    // 4. Ready preflight still requires risk acknowledgement before Prepare update runs
    let mut rt = panel(scenes::fw_review_ready());
    let _ = rt.try_click_by_role_in("fw-review-actions", "button", "Prepare update");
    assert!(sent(&mut rt).is_empty(), "must require risk acknowledgement first");
    rt.click_by_role_in("fw-recovery", "switch", "Acknowledge recovery & compatibility risk");
    rt.click_by_role_in("fw-review-actions", "button", "Prepare update");
    assert_eq!(sent(&mut rt), ["holos firmware prepare --acknowledge-risk --json"]);
}

#[test]
fn firmware_maintenance_locks_sidebar_and_drives_verify_finish_and_recovery() {
    // Sidebar displays Maintenance and disables Recenter
    assert_eq!(identity(scenes::fw_maintenance()), "XREAL 1S: Maintenance");

    let mut rt = panel(scenes::fw_maintenance());
    assert!(!rt.state.in_reach(), "glasses writes must be locked during maintenance");
    let _ = rt.try_click_by_role_in("actions", "button", "Recenter");
    assert!(sent(&mut rt).is_empty());

    rt.click_by_role_in("fw-maint-actions", "button", "Update finished — verify");
    assert_eq!(sent(&mut rt), ["holos firmware verify --session fw-demo-1 --json"]);

    rt.click_by_role_in("fw-maint-actions", "button", "Return to updater");
    assert_eq!(sent(&mut rt), ["holos firmware open --session fw-demo-1 --json"]);

    // Verified screen offers audio test and Finish maintenance
    let mut rt = panel(scenes::fw_verified());
    rt.click_by_role_in("fw-verify-results", "button", "Test audio");
    assert_eq!(sent(&mut rt), ["holos firmware audio-test --json"]);
    rt.click_by_role_in("fw-maint-actions", "button", "Finish maintenance");
    assert_eq!(sent(&mut rt), ["holos firmware finish --session fw-demo-1 --json"]);

    // Recovery screen opens official recovery portal explicitly
    let mut rt = panel(scenes::fw_recovery_needed());
    rt.click_by_role_in("fw-maint-actions", "button", "Open official recovery");
    assert_eq!(sent(&mut rt), ["holos firmware open --session fw-demo-1 --recovery --json"]);
}

#[test]
fn viture_shows_vendor_guidance_and_all_firmware_views_fit_narrow_480px_window() {
    let mut rt = panel(scenes::viture(Tab::Glasses));
    rt.click_by_role_in("firmware", "button", "VITURE Firmware Updater");
    assert_eq!(sent(&mut rt), ["xdg-open https://www.viture.com/en-US/firmware/update"]);

    // Narrow 480px layout smoke test across every firmware scene
    for s in [
        scenes::fw_available(),
        scenes::fw_review_blocked(),
        scenes::fw_review_ready(),
        scenes::fw_maintenance(),
        scenes::fw_verified(),
        scenes::fw_recovery_needed(),
    ] {
        let rt = sized(s, (480.0, 900.0));
        assert!(rt.find("window").is_some());
    }
}

#[test]
fn hands_view_reports_real_device_rate_and_external_source() {
    let mut hands = scenes::pinching();
    hands.source = "/dev/video0".into();
    hands.fps = 24.6;
    let rt = seeing(hands.clone());
    let texts: Vec<_> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|s| s.contains("/dev/video0")));
    assert!(texts.iter().any(|s| s.contains("24.6 fps")));
    hands.source = "external".into();
    hands.enabled = false;
    let external = seeing(hands);
    assert_eq!(external.state.camera_on(), Some(false));
    view_says(&external, "One hand: Pinch Drag");
}

#[test]
fn acoustic_triggers_are_set_up_with_or_without_glasses() {
    let controls = [
        ("listening", "switch", "Acoustic triggers", "holos acoustic on --save"),
        ("listening", "switch", "Acoustic triggers", "holos acoustic off --save"),
        ("mode", "radio", "Spatial", "holos acoustic mode spatial --save"),
        ("mode", "radio", "Passthrough", "holos acoustic mode passthrough --save"),
        ("mode", "radio", "Desktop", "holos acoustic mode desktop --save"),
        ("typing-guard", "switch", "Keyboard typing guard", "holos config set acoustic.typing_guard false"),
        ("speech-guard", "switch", "Speech & cough rejection", "holos config set acoustic.speech_guard false"),
        ("builtin-detectors", "switch", "Built-in sound detectors", "holos config set acoustic.builtin_detectors false"),
        ("double-click-action", "radio", "Former", "holos config set acoustic.preset.double_click former"),
        ("pop-action", "radio", "Play / Pause", "holos config set acoustic.preset.pop play_pause"),
        (
            "source",
            "button",
            "Live test",
            "omarchy-launch-floating-terminal-with-presentation holos acoustic test --local",
        ),
        ("cal-click", "button", "Train", "holos acoustic calibrate start click"),
        ("cal-pop", "button", "Train", "holos acoustic calibrate start pop"),
        ("cal-keyboard", "button", "Train", "holos acoustic calibrate start keyboard"),
        ("cal-hiss", "button", "Train", "holos acoustic calibrate start hiss"),
    ];
    for s in [scenes::worn(Tab::Acoustic), scenes::unplugged(Tab::Acoustic)] {
        let mut rt = panel(s);
        for (within, role, name, command) in controls {
            rt.click_by_role_in(within, role, name);
            assert_eq!(sent(&mut rt), [command], "{name}");
        }
    }

    // Active calibration exposes Cancel in both the banner and the active row, and trained sounds expose Clear.
    let mut cal_state = scenes::blank();
    scenes::ALL
        .iter()
        .find(|(n, _)| *n == "acoustic-calibrating")
        .unwrap()
        .1(&mut cal_state);
    let mut rt_cal = panel(cal_state);
    rt_cal.click_by_role_in("calibrating-banner", "button", "Cancel");
    assert_eq!(sent(&mut rt_cal), ["holos acoustic calibrate cancel"]);

    let mut active_state = scenes::blank();
    scenes::ALL
        .iter()
        .find(|(n, _)| *n == "acoustic-active")
        .unwrap()
        .1(&mut active_state);
    let mut rt_act = panel(active_state);
    rt_act.click_by_role_in("cal-click", "button", "Clear Tongue click");
    assert_eq!(sent(&mut rt_act), ["holos acoustic profile delete click"]);

    // Disconnected daemon must never falsely claim the microphone is off and private.
    let mut offline = scenes::unplugged(Tab::Acoustic);
    offline.live = None;
    let rt = panel(offline);
    assert!(rt.find_by_role("img", "Microphone state unknown").is_ok());
}
