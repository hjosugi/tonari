//! A virtual or mirrored monitor plus input injection through mutter's D-Bus API.
//!
//! This is the private API gnome-remote-desktop uses. Mutter ties every
//! session to the D-Bus connection that created it, so the monitor goes away
//! by itself if this process dies.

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

const CURSOR_EMBEDDED: u32 = 1;

/// The source geometry is in stream pixels. Mutter applies the desktop
/// scale and monitor origin to absolute input after we undo any downscaling.
#[derive(Debug, Clone)]
pub struct Primary {
    pub connector: String,
    pub width: u32,
    pub height: u32,
    pub refresh: f64,
}

impl Primary {
    pub fn current(bus: &gio::DBusConnection) -> anyhow::Result<Self> {
        const NAME: &str = "org.gnome.Mutter.DisplayConfig";
        let state = call(
            bus,
            NAME,
            "/org/gnome/Mutter/DisplayConfig",
            NAME,
            "GetCurrentState",
            None,
            "(ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})",
        )?;
        let logical = state
            .child_value(2)
            .iter()
            .find(|m| m.child_get::<bool>(4) && m.child_value(5).n_children() > 0)
            .ok_or_else(|| anyhow::anyhow!("no active primary monitor to mirror"))?;
        let spec = logical.child_value(5).child_value(0);
        let monitor = state
            .child_value(1)
            .iter()
            .find(|m| m.child_value(0) == spec)
            .ok_or_else(|| anyhow::anyhow!("primary monitor disappeared"))?;
        let mode = monitor
            .child_value(1)
            .iter()
            .find(|mode| {
                glib::VariantDict::new(Some(&mode.child_value(6)))
                    .lookup::<bool>("is-current")
                    .ok()
                    .flatten()
                    == Some(true)
            })
            .ok_or_else(|| anyhow::anyhow!("primary monitor has no active mode"))?;
        let mut width = u32::try_from(mode.child_get::<i32>(1))?;
        let mut height = u32::try_from(mode.child_get::<i32>(2))?;
        // Quarter turns, including flipped orientations.
        if logical.child_get::<u32>(3) % 2 != 0 {
            std::mem::swap(&mut width, &mut height);
        }
        let refresh = mode.child_get::<f64>(3);
        anyhow::ensure!(
            width >= 64 && height >= 64 && refresh.is_finite() && refresh > 0.,
            "invalid primary monitor mode"
        );
        Ok(Self {
            connector: spec.child_get(0),
            width,
            height,
            refresh,
        })
    }

    /// Keep the physical aspect ratio. The requested mode is a ceiling, and
    /// the NV12 encoder needs even dimensions.
    pub fn fit(&self, width: u32, height: u32) -> (u32, u32, f64) {
        let scale = (f64::from(width) / f64::from(self.width))
            .min(f64::from(height) / f64::from(self.height))
            .min(1.);
        let even = |n| ((f64::from(n) * scale).round() as u32 & !1).max(2);
        (even(self.width), even(self.height), self.refresh)
    }
}

pub struct Monitor {
    bus: gio::DBusConnection,
    pub(crate) rd_path: String,
    stream_path: String,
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
        width: u32,
        height: u32,
        refresh: f64,
        primary: Option<&Primary>,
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
        props.insert_value("cursor-mode", &CURSOR_EMBEDDED.to_variant());
        let (method, args, pointer_scale) = if let Some(primary) = primary {
            let scale = (
                f64::from(primary.width) / f64::from(width),
                f64::from(primary.height) / f64::from(height),
            );
            (
                "RecordMonitor",
                Variant::tuple_from_iter([primary.connector.to_variant(), props.end()]),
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

#[cfg(test)]
mod tests {
    use super::Primary;
    #[test]
    fn mirror_preserves_aspect_ratio_and_never_upscales() {
        let primary = Primary {
            connector: "test".into(),
            width: 1920,
            height: 1080,
            refresh: 60.0,
        };
        assert_eq!(primary.fit(1280, 800), (1280, 720, 60.0));
        assert_eq!(primary.fit(3840, 2160), (1920, 1080, 60.0));
        assert_eq!(primary.fit(800, 600), (800, 450, 60.0));
    }
}
