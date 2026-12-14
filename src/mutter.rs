//! A virtual monitor plus input injection through mutter's D-Bus API.
//!
//! This is the private API gnome-remote-desktop uses. Mutter ties every
//! session to the D-Bus connection that created it, so the monitor goes away
//! by itself if this process dies.

use gtk4::gio;
use gtk4::gio::prelude::*;
use gtk4::glib::{self, Variant, VariantTy};

const RD_BUS: &str = "org.gnome.Mutter.RemoteDesktop";
const RD_PATH: &str = "/org/gnome/Mutter/RemoteDesktop";
const RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const SC_BUS: &str = "org.gnome.Mutter.ScreenCast";
const SC_PATH: &str = "/org/gnome/Mutter/ScreenCast";
const SC_SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
const SC_STREAM: &str = "org.gnome.Mutter.ScreenCast.Stream";

pub const CURSOR_HIDDEN: u32 = 0;

pub struct VirtualMonitor {
    bus: gio::DBusConnection,
    rd_path: String,
    stream_path: String,
    subs: Vec<gio::SignalSubscription>,
    stopped: bool,
}

fn call(
    bus: &gio::DBusConnection,
    name: &str,
    path: &str,
    iface: &str,
    method: &str,
    params: Option<&Variant>,
    reply: &str,
) -> Result<Variant, glib::Error> {
    bus.call_sync(
        Some(name),
        path,
        iface,
        method,
        params,
        Some(VariantTy::new(reply).unwrap()),
        gio::DBusCallFlags::NONE,
        5000,
        gio::Cancellable::NONE,
    )
}

fn object_path(v: &Variant) -> String {
    v.child_value(0).str().unwrap_or_default().to_string()
}

impl VirtualMonitor {
    /// Create the monitor. `on_node` runs with the PipeWire node id once
    /// mutter has set up the stream; `on_closed` runs if mutter ends the
    /// session on its own (for example when the user stops it from the
    /// GNOME panel).
    pub fn start(
        bus: &gio::DBusConnection,
        width: u32,
        height: u32,
        refresh: f64,
        on_node: impl Fn(u32) + 'static,
        on_closed: impl Fn() + 'static,
    ) -> Result<VirtualMonitor, glib::Error> {
        let rd_path = object_path(&call(
            bus,
            RD_BUS,
            RD_PATH,
            RD_BUS,
            "CreateSession",
            None,
            "(o)",
        )?);
        let session_id = call(
            bus,
            RD_BUS,
            &rd_path,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&(RD_SESSION, "SessionId").to_variant()),
            "(v)",
        )?
        .child_value(0)
        .as_variant()
        .and_then(|v| v.str().map(str::to_string))
        .unwrap_or_default();

        let sc_props = glib::VariantDict::new(None);
        sc_props.insert_value("remote-desktop-session-id", &session_id.to_variant());
        let sc_path = object_path(&call(
            bus,
            SC_BUS,
            SC_PATH,
            SC_BUS,
            "CreateSession",
            Some(&Variant::tuple_from_iter([sc_props.end()])),
            "(o)",
        )?);

        let mode = glib::VariantDict::new(None);
        mode.insert_value("size", &(width, height).to_variant());
        mode.insert_value("refresh-rate", &refresh.to_variant());
        mode.insert_value("is-preferred", &true.to_variant());
        let props = glib::VariantDict::new(None);
        props.insert_value("cursor-mode", &CURSOR_HIDDEN.to_variant());
        // Behave like a real monitor rather than a screen share.
        props.insert_value("is-platform", &true.to_variant());
        props.insert_value(
            "modes",
            &Variant::array_from_iter_with_type(VariantTy::VARDICT, [mode.end()]),
        );
        let stream_path = object_path(&call(
            bus,
            SC_BUS,
            &sc_path,
            SC_SESSION,
            "RecordVirtual",
            Some(&Variant::tuple_from_iter([props.end()])),
            "(o)",
        )?);

        // Match on the object path only: signals carry mutter's unique name,
        // not the well-known one.
        let mut subs = Vec::new();
        subs.push(bus.subscribe_to_signal(
            None,
            Some(SC_STREAM),
            Some("PipeWireStreamAdded"),
            Some(&stream_path),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some((node,)) = signal.parameters.get::<(u32,)>() {
                    log::info!("PipeWire node {node} ready");
                    on_node(node);
                }
            },
        ));
        subs.push(bus.subscribe_to_signal(
            None,
            Some(RD_SESSION),
            Some("Closed"),
            Some(&rd_path),
            None,
            gio::DBusSignalFlags::NONE,
            move |_| on_closed(),
        ));
        call(bus, RD_BUS, &rd_path, RD_SESSION, "Start", None, "()")?;
        log::info!("virtual monitor {width}x{height}@{refresh:.2} requested ({stream_path})");
        let vm = VirtualMonitor {
            bus: bus.clone(),
            rd_path,
            stream_path,
            subs,
            stopped: false,
        };
        vm.prime_devices();
        Ok(vm)
    }

    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.subs.clear();
        if let Err(e) = call(
            &self.bus,
            RD_BUS,
            &self.rd_path,
            RD_SESSION,
            "Stop",
            None,
            "()",
        ) {
            log::debug!("Stop: {e}");
        }
        log::info!("virtual monitor removed");
    }

    /// Mutter creates the session's virtual pointer and keyboard on their
    /// first event. On a seat without physical devices (a headless session)
    /// that first event changes the seat's capabilities, and everything sent
    /// before clients bind the new pointer and keyboard is lost. Create both
    /// now with events that do nothing: a zero relative motion and a tap of
    /// KEY_RESERVED, which has no keysym.
    fn prime_devices(&self) {
        self.notify("NotifyPointerMotionRelative", (0.0f64, 0.0f64).to_variant());
        self.notify("NotifyKeyboardKeycode", (0u32, true).to_variant());
        self.notify("NotifyKeyboardKeycode", (0u32, false).to_variant());
    }

    /// Fire-and-forget input call; errors are logged.
    fn notify(&self, method: &'static str, params: Variant) {
        if self.stopped {
            return;
        }
        self.bus.call(
            Some(RD_BUS),
            &self.rd_path,
            RD_SESSION,
            method,
            Some(&params),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
            move |res| {
                if let Err(e) = res {
                    log::warn!("{method} failed: {e}");
                }
            },
        );
    }

    pub fn motion(&self, x: f64, y: f64) {
        self.notify(
            "NotifyPointerMotionAbsolute",
            (self.stream_path.as_str(), x, y).to_variant(),
        );
    }

    pub fn button(&self, code: u32, pressed: bool) {
        self.notify("NotifyPointerButton", (code as i32, pressed).to_variant());
    }

    pub fn key(&self, code: u32, pressed: bool) {
        self.notify("NotifyKeyboardKeycode", (code, pressed).to_variant());
    }

    pub fn axis(&self, dx: f64, dy: f64, flags: u32) {
        self.notify("NotifyPointerAxis", (dx, dy, flags).to_variant());
    }

    pub fn axis_discrete(&self, axis: u32, steps: i32) {
        self.notify("NotifyPointerAxisDiscrete", (axis, steps).to_variant());
    }
}

impl Drop for VirtualMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}
