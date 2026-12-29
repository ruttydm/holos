//! `holos-panel`: the control panel for Holos, its AR glasses and its hand tracking.

#![forbid(unsafe_code)]

mod model;
mod scenes;
mod state;
mod system;
#[cfg(test)]
mod tests;
mod theme;
mod ui;

use std::time::Duration;

use rune::{App, AppSpec, Key, KeyEvent, Tx};

use state::{Out, State, Tab};
use system::{First, System};

const HELP: &str = "Control panel for Holos multi-brand AR glasses and hand tracking

Usage: holos-panel [--tab NAME]

  -t, --tab NAME   Page to open: glasses, hands, acoustic, desktop, profiles, automation or sensors
                   (optics, gestures, camera, sound, mic, sense and telemetry work too)
  -h, --help       Show this";

/// The page asked for on the command line.
fn tab_asked(args: &[String]) -> Result<Option<Tab>, String> {
    let mut args = args.iter();
    let mut tab = None;
    while let Some(arg) = args.next() {
        let name = match arg.as_str() {
            "-t" | "--tab" => args.next().ok_or("--tab needs the name of a page")?,
            a => a.strip_prefix("--tab=").ok_or_else(|| format!("unknown option {a}"))?,
        };
        tab = Some(Tab::named(name).ok_or_else(|| format!("there is no page called {name}"))?);
    }
    Ok(tab)
}

fn main() {
    if std::env::args().any(|a| a == "-h" || a == "--help") {
        println!("{HELP}");
        return;
    }
    let tab = tab_asked(rune::extra_args()).unwrap_or_else(|why| {
        eprintln!("holos-panel: {why}\n\n{HELP}");
        std::process::exit(2);
    });

    let app = app();
    let handle = app.handle();
    app.init_send(First::read, move |first| State::new(first, Out::Kept(Vec::new()), tab.unwrap_or_default()))
        .on_ready(move |_| {
            // Not before: a frame should never wait for the daemon.
            let system = System::start(handle.clone());
            handle.update_if(move |s, _| {
                s.connect(system);
                false
            });
        })
        .run();
}

fn app() -> App<State> {
    App::new(AppSpec::<State> {
        min_size: Some((480.0, 420.0)),
        scenes: scenes::ALL,
        poll: Some(|s, _, tx| s.tick(tx)),
        on_key: Some(on_key),
        ..AppSpec::new("Holos", (820.0, 740.0), scenes::blank, ui::view)
    })
    .app_id("holos-panel")
    // Only the sensors and hands move by themselves, and they look smooth enough at this.
    .ambient_fps(60.0)
    .on_visibility(|s, shows, _| s.set_hidden(!shows))
    .on_quit_cleanup(Duration::from_secs(3), |s, cleanup, _| match &s.out {
        Out::System(system) => {
            let system = system.clone();
            std::thread::spawn(move || {
                system.finish_queue();
                cleanup.finish();
            });
        }
        Out::Kept(_) => cleanup.finish(),
    })
}

fn on_key(s: &mut State, key: &KeyEvent, tx: &mut Tx) -> bool {
    match &key.key {
        Key::Escape if s.deleting.is_some() => s.deleting = None,
        Key::Escape if s.fw_open && !s.in_maintenance() => s.close_firmware_review(),
        Key::Escape => tx.close_window(),
        Key::Command('r') => s.refresh(),
        Key::Command(digit) => {
            let tab = digit.to_digit(10).and_then(|n| Tab::ALL.get((n as usize).wrapping_sub(1)));
            let Some(tab) = tab else { return false };
            s.show(*tab);
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod arguments {
    use super::*;

    #[test]
    fn pages_open_by_their_old_names_too() {
        let ask = |args: &[&str]| tab_asked(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>());
        assert_eq!(ask(&[]), Ok(None));
        for (names, tab) in [
            (&["glasses", "optics"][..], Tab::Glasses),
            (&["hands", "gestures", "camera"], Tab::Hands),
            (&["acoustic", "sound", "mic", "voice"], Tab::Acoustic),
            (&["desktop", "display", "parallax"], Tab::Desktop),
            (&["profiles", "profile"], Tab::Profiles),
            (&["automation", "sense"], Tab::Automation),
            (&["sensors", "Telemetry", "info"], Tab::Sensors),
        ] {
            for name in names {
                assert_eq!(ask(&["--tab", name]), Ok(Some(tab)), "{name}");
            }
        }
        assert_eq!(ask(&["-t", "hands"]), Ok(Some(Tab::Hands)));
        assert_eq!(ask(&["--tab=sense"]), Ok(Some(Tab::Automation)));
        assert!(ask(&["--tab", "nowhere"]).is_err());
        assert!(ask(&["--tab"]).is_err());
    }
}
