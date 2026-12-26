//! A virtual or mirrored monitor plus input injection through mutter's D-Bus API.
//!
//! This is the private API gnome-remote-desktop uses. Mutter ties every
//! session to the D-Bus connection that created it, so the monitor goes away
//! by itself if this process dies.

mod layout;
pub use layout::{Output, Snapshot};

use crate::proto::{Desktop, Screen, Side};
use anyhow::Context;
use gtk4::gio;
use gtk4::gio::prelude::*;
use gtk4::glib::{self, Variant, VariantTy};

pub(crate) const RD_BUS: &str = "org.gnome.Mutter.RemoteDesktop";
const RD_PATH: &str = "/org/gnome/Mutter/RemoteDesktop";
pub(crate) const RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const SC_BUS: &str = "org.gnome.Mutter.ScreenCast";
const SC_PATH: &str = "/org/gnome/Mutter/ScreenCast";
const SC_SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
const SC_STREAM: &str = "org.gnome.Mutter.ScreenCast.Stream";

pub enum Capture<'a> {
    Virtual,
    Mirror(&'a Output),
}

pub struct Monitor {
    bus: gio::DBusConnection,
    pub(crate) rd_path: String,
    stream_path: String,
    sc_path: String,
    physical: Vec<(String, Output)>,
    extra: Option<Variant>,
    pointer_scale: (f64, f64),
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

impl Monitor {
    /// Create the monitor. `on_node` runs with the PipeWire node id once
    /// mutter has set up the stream; `on_closed` runs if mutter ends the
    /// session on its own (for example when the user stops it from the
    /// GNOME panel).
    pub fn start(
        bus: &gio::DBusConnection,
        (width, height, refresh): (u32, u32, f64),
        embed_cursor: bool,
        capture: Capture<'_>,
        on_node: impl Fn(u32) + 'static,
        on_closed: impl Fn() + 'static,
    ) -> Result<Monitor, glib::Error> {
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

        let props = glib::VariantDict::new(None);
        // Mutter cursor-mode 0 hides the cursor in the stream, 1 embeds it.
        props.insert_value("cursor-mode", &u32::from(embed_cursor).to_variant());
        let (method, args, pointer_scale) = if let Capture::Mirror(primary) = capture {
            let scale = (
                f64::from(primary.screen.width) / f64::from(width),
                f64::from(primary.screen.height) / f64::from(height),
            );
            (
                "RecordMonitor",
                Variant::tuple_from_iter([primary.screen.connector.to_variant(), props.end()]),
                scale,
            )
        } else {
            let mode = glib::VariantDict::new(None);
            mode.insert_value("size", &(width, height).to_variant());
            mode.insert_value("refresh-rate", &refresh.to_variant());
            mode.insert_value("is-preferred", &true.to_variant());
            props.insert_value("is-platform", &true.to_variant());
            props.insert_value(
                "modes",
                &Variant::array_from_iter_with_type(VariantTy::VARDICT, [mode.end()]),
            );
            (
                "RecordVirtual",
                Variant::tuple_from_iter([props.end()]),
                (1.0, 1.0),
            )
        };
        let stream_path = object_path(&call(
            bus,
            SC_BUS,
            &sc_path,
            SC_SESSION,
            method,
            Some(&args),
            "(o)",
        )?);

        // GDBus tracks the unique owner of each well-known Mutter name.
        let mut subs = Vec::new();
        subs.push(bus.subscribe_to_signal(
            Some(SC_BUS),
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
            Some(RD_BUS),
            Some(RD_SESSION),
            Some("Closed"),
            Some(&rd_path),
            None,
            gio::DBusSignalFlags::NONE,
            move |_| on_closed(),
        ));
        call(bus, RD_BUS, &rd_path, RD_SESSION, "Start", None, "()")?;
        log::info!("{method} {width}x{height}@{refresh:.2} requested ({stream_path})");
        let vm = Monitor {
            bus: bus.clone(),
            rd_path,
            stream_path,
            sc_path,
            physical: Vec::new(),
            extra: None,
            pointer_scale,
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
        log::info!("capture stopped");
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
                if res.is_err() {
                    log::warn!("{method} failed");
                }
            },
        );
    }

    pub fn identify(
        &mut self,
        before: &Snapshot,
        position: Option<Side>,
        anchor: Option<&str>,
    ) -> anyhow::Result<()> {
        let now = Snapshot::current(&self.bus)?;
        let extra = now
            .added(before)
            .context("cannot identify the new display")?;
        self.extra = Some(extra.spec());
        if let Some(side) = position {
            now.place(&self.bus, before, extra, anchor, side)?;
        }
        Ok(())
    }

    pub fn has_targets(&self) -> bool {
        !self.physical.is_empty()
    }

    /// Mutter closes RecordMonitor streams when a physical output moves.
    /// Bind them after Start and placement, then replace only stale targets.
    /// Input uses the object paths without PipeWire consumers or encoders.
    pub fn refresh_targets(&mut self, state: &Snapshot, multi: bool) {
        let mut previous = std::mem::take(&mut self.physical);
        for output in state.physical(multi) {
            let path = if let Some(index) = previous.iter().position(|(_, old)| {
                old.spec() == output.spec()
                    && old.screen.area == output.screen.area
                    && old.same_mode(output)
            }) {
                previous.swap_remove(index).0
            } else {
                let args = Variant::tuple_from_iter([
                    output.screen.connector.to_variant(),
                    glib::VariantDict::new(None).end(),
                ]);
                match call(
                    &self.bus,
                    SC_BUS,
                    &self.sc_path,
                    SC_SESSION,
                    "RecordMonitor",
                    Some(&args),
                    "(o)",
                ) {
                    Ok(reply) => object_path(&reply),
                    Err(_) => {
                        log::warn!("physical pointer target unavailable");
                        continue;
                    }
                }
            };
            self.physical.push((path, output.clone()));
        }
    }

    pub fn layout(&self, state: &Snapshot) -> Option<Desktop> {
        let extra = self.extra.as_ref()?;
        let view = state.find(extra)?.screen.area;
        let screens = self
            .physical
            .iter()
            .map(|(_, o)| o.screen.clone())
            .collect();
        let desktop = Desktop { view, screens };
        desktop.valid().then_some(desktop)
    }

    pub fn primary(&self) -> Option<&Screen> {
        self.physical
            .iter()
            .find(|(_, o)| o.screen.primary)
            .map(|(_, o)| &o.screen)
    }

    pub fn physical_motion(&self, monitor: Option<&str>, x: f64, y: f64) {
        if let Some((path, output)) = self
            .physical
            .iter()
            .find(|(_, o)| monitor.map_or(o.screen.primary, |n| o.screen.connector == n))
            && (0.0..f64::from(output.screen.width)).contains(&x)
            && (0.0..f64::from(output.screen.height)).contains(&y)
        {
            self.notify(
                "NotifyPointerMotionAbsolute",
                (path.as_str(), x, y).to_variant(),
            );
        }
    }

    pub fn motion(&self, x: f64, y: f64) {
        self.notify(
            "NotifyPointerMotionAbsolute",
            (
                self.stream_path.as_str(),
                x * self.pointer_scale.0,
                y * self.pointer_scale.1,
            )
                .to_variant(),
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

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop();
    }
}
