//! A fullscreen window that appends every key, click and scroll it receives
//! to a file. scripts/e2e.sh runs it inside a nested mutter.
//!
//!     cargo run --example input-logger -- /tmp/input.log [--clock] [--output=Meta-1]
//!
//! With --paste it takes the files on the clipboard at Ctrl+V and at a right
//! click, as a file manager would, and logs where they are.
//!
//! With --clock it also redraws every frame and paints the current
//! monotonic milliseconds, draw number and check word in three rows of
//! 32 blocks, which `tonari probe --latency` reads from the decoded video.

use std::io::Write;

use gtk4::prelude::*;
use gtk4::{gdk, glib};

fn main() -> glib::ExitCode {
    let path = std::env::args()
        .nth(1)
        .expect("usage: input-logger FILE [--clock]");
    let clock = std::env::args().any(|a| a == "--clock");
    let output = std::env::args().find_map(|a| a.strip_prefix("--output=").map(str::to_owned));
    let pastes = std::env::args().any(|a| a == "--paste");
    let app = gtk4::Application::builder()
        .application_id("io.github.hjosugi.tonari.InputLogger")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| {
        let log = std::rc::Rc::new(std::cell::RefCell::new(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .expect("open log"),
        ));
        let window = gtk4::ApplicationWindow::builder()
            .application(app)
            .title("input-logger")
            .build();
        if clock {
            let area = gtk4::DrawingArea::new();
            let count = std::cell::Cell::new(0u32);
            area.set_draw_func(move |_, cr, w, _h| {
                cr.set_source_rgb(0.5, 0.5, 0.5);
                let _ = cr.paint();
                let ms = (glib::monotonic_time() / 1000) as u32;
                let seq = count.get();
                count.set(seq.wrapping_add(1));
                let block = f64::from(w) / 40.0;
                for (row, word) in [ms, seq, ms ^ seq ^ 0xa55a_f00f].into_iter().enumerate() {
                    for bit in 0..32 {
                        let on = word >> (31 - bit) & 1 == 1;
                        let v = if on { 1.0 } else { 0.0 };
                        cr.set_source_rgb(v, v, v);
                        cr.rectangle(f64::from(bit) * block, row as f64 * block, block, block);
                        let _ = cr.fill();
                    }
                }
            });
            area.add_tick_callback(|w, _| {
                w.queue_draw();
                glib::ControlFlow::Continue
            });
            window.set_child(Some(&area));
        } else {
            window.set_child(Some(&gtk4::Label::new(Some("tonari input logger"))));
        }
        let ctrl = gtk4::EventControllerLegacy::new();
        let l = log.clone();
        let motion = output.is_some();
        let clipboard = window.clipboard();
        ctrl.connect_event(move |_, ev| {
            let paste = match ev.event_type() {
                gdk::EventType::KeyPress => ev.downcast_ref::<gdk::KeyEvent>().is_some_and(|k| {
                    k.keyval().to_lower() == gdk::Key::v
                        && k.modifier_state().contains(gdk::ModifierType::CONTROL_MASK)
                }),
                gdk::EventType::ButtonPress => ev
                    .downcast_ref::<gdk::ButtonEvent>()
                    .is_some_and(|b| b.button() == 3),
                _ => false,
            };
            if pastes && paste {
                let log = l.clone();
                let files = clipboard
                    .read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT);
                glib::spawn_future_local(async move {
                    let paths = files
                        .await
                        .ok()
                        .and_then(|v| v.get::<gdk::FileList>().ok())
                        .map(|list| {
                            list.files()
                                .iter()
                                .filter_map(|f| f.path())
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join("|")
                        });
                    let line = paths.map_or("paste failed".into(), |p| format!("pasted {p}"));
                    let _ = writeln!(log.borrow_mut(), "{line}");
                });
            }
            let line = match ev.event_type() {
                gdk::EventType::MotionNotify if motion => {
                    ev.position().map(|(x, y)| format!("motion {x:.0},{y:.0}"))
                }
                gdk::EventType::KeyPress => ev.downcast_ref::<gdk::KeyEvent>().map(|k| {
                    let alt = if k.modifier_state().contains(gdk::ModifierType::ALT_MASK) {
                        "Alt+"
                    } else {
                        ""
                    };
                    format!("key {alt}{}", k.keyval().name().unwrap_or_default())
                }),
                gdk::EventType::ButtonPress => ev.downcast_ref::<gdk::ButtonEvent>().map(|b| {
                    let (x, y) = ev.position().unwrap_or_default();
                    format!("button {} at {x:.0},{y:.0}", b.button())
                }),
                gdk::EventType::ButtonRelease => ev.downcast_ref::<gdk::ButtonEvent>().map(|b| {
                    let (x, y) = ev.position().unwrap_or_default();
                    format!("release {} at {x:.0},{y:.0}", b.button())
                }),
                gdk::EventType::Scroll => ev
                    .downcast_ref::<gdk::ScrollEvent>()
                    .map(|s| format!("scroll {:?}", s.direction())),
                _ => None,
            };
            if let Some(line) = line {
                let _ = writeln!(l.borrow_mut(), "{line}");
            }
            glib::Propagation::Proceed
        });
        window.add_controller(ctrl);
        if let Some(name) = &output {
            let monitor = WidgetExt::display(&window)
                .monitors()
                .iter::<gdk::Monitor>()
                .flatten()
                .find(|m| m.connector().as_deref() == Some(name.as_str()))
                .expect("test output not found");
            window.fullscreen_on_monitor(&monitor);
        } else {
            window.fullscreen();
        }
        window.present();
        let _ = writeln!(log.borrow_mut(), "ready");
    });
    app.run_with_args::<&str>(&[])
}
