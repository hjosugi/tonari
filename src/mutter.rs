//! A virtual or mirrored monitor plus input injection through mutter's D-Bus API.
//!
//! This is the private API gnome-remote-desktop uses. Mutter ties every
//! session to the D-Bus connection that created it, so the monitor goes away
//! by itself if this process dies.

use crate::proto::Side;
use anyhow::{Context, ensure};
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
const DISPLAY: &str = "org.gnome.Mutter.DisplayConfig";
const DISPLAY_PATH: &str = "/org/gnome/Mutter/DisplayConfig";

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
    fn state(bus: &gio::DBusConnection) -> Result<Variant, glib::Error> {
        call(
            bus,
            DISPLAY,
            DISPLAY_PATH,
            DISPLAY,
            "GetCurrentState",
            None,
            "(ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})",
        )
    }
    pub fn current(bus: &gio::DBusConnection) -> anyhow::Result<Self> {
        let state = Self::state(bus)?;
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

// Snapshot the single active connector before RecordVirtual. Never infer
// ownership from the order of displays or from a "Meta-" prefix alone.
fn single_output(bus: &gio::DBusConnection) -> Option<Variant> {
    let logical = Primary::state(bus).ok()?.child_value(2);
    if logical.n_children() != 1 {
        return None;
    }
    let specs = logical.child_value(0).child_value(5);
    (specs.n_children() == 1).then(|| specs.child_value(0))
}

fn origins(side: Side, main: (i32, i32), extra: (i32, i32)) -> [(i32, i32); 2] {
    match side {
        Side::Left => [(extra.0, 0), (0, 0)],
        Side::Right => [(0, 0), (main.0, 0)],
        Side::Top => [(0, extra.1), (0, 0)],
        Side::Bottom => [(0, 0), (0, main.1)],
    }
}

/// Only change origins, temporarily, at the serial we just inspected. Reject
/// cloned, leased and multi-output layouts instead of rebuilding them.
fn place_new_output(
    bus: &gio::DBusConnection,
    original: &Variant,
    side: Side,
) -> anyhow::Result<()> {
    let state = Primary::state(bus)?;
    let outputs = state.child_value(1);
    let logical = state.child_value(2);
    ensure!(logical.n_children() == 2, "expected two active displays");
    for output in outputs.iter() {
        let props = glib::VariantDict::new(Some(&output.child_value(2)));
        ensure!(
            props.lookup::<bool>("is-for-lease")? != Some(true),
            "leased display"
        );
    }
    let props = glib::VariantDict::new(Some(&state.child_value(3)));
    let physical = props.lookup::<u32>("layout-mode")? == Some(2);
    let mut screens = Vec::new();
    let mut sizes = [(0, 0); 2];
    for primary in [true, false] {
        let screen = logical
            .iter()
            .find(|l| l.child_get::<bool>(4) == primary)
            .context("primary display changed")?;
        let specs = screen.child_value(5);
        ensure!(specs.n_children() == 1, "cloned output");
        let spec = specs.child_value(0);
        if primary {
            ensure!(spec == *original, "primary display changed");
        } else {
            ensure!(
                spec.child_get::<String>(1) == "MetaVendor"
                    && spec.child_get::<String>(2) == "Virtual remote monitor",
                "unexpected second display"
            );
        }
        let output = outputs
            .iter()
            .find(|o| o.child_value(0) == spec)
            .context("output disappeared")?;
        let mode = output
            .child_value(1)
            .iter()
            .find(|mode| {
                glib::VariantDict::new(Some(&mode.child_value(6)))
                    .lookup::<bool>("is-current")
                    .ok()
                    .flatten()
                    == Some(true)
            })
            .context("missing current mode")?;
        let scale = screen.child_get::<f64>(2);
        let transform = screen.child_get::<u32>(3);
        let divisor = if physical { 1. } else { scale };
        let dim = |i| (f64::from(mode.child_get::<i32>(i)) / divisor).round() as i32;
        sizes[screens.len()] = if transform % 2 == 0 {
            (dim(1), dim(2))
        } else {
            (dim(2), dim(1))
        };
        let current = glib::VariantDict::new(Some(&output.child_value(2)));
        let options = glib::VariantDict::new(None);
        for key in ["color-mode", "rgb-range"] {
            if let Some(value) = current.lookup_value(key, Some(VariantTy::UINT32)) {
                options.insert_value(key, &value);
            }
        }
        // Leaving this out turns underscanning off.
        if let Some(on) = current.lookup::<bool>("is-underscanning")? {
            options.insert_value("underscanning", &on.to_variant());
        }
        let monitor =
            Variant::tuple_from_iter([spec.child_value(0), mode.child_value(0), options.end()]);
        screens.push((screen, monitor));
    }
    let positions = origins(side, sizes[0], sizes[1]);
    if screens
        .iter()
        .zip(positions)
        .all(|((s, _), p)| (s.child_get::<i32>(0), s.child_get::<i32>(1)) == p)
    {
        return Ok(());
    }
    let layout = screens
        .into_iter()
        .zip(positions)
        .map(|((screen, output), (x, y))| {
            Variant::tuple_from_iter([
                x.to_variant(),
                y.to_variant(),
                screen.child_value(2),
                screen.child_value(3),
                screen.child_value(4),
                Variant::array_from_iter_with_type(VariantTy::new("(ssa{sv})").unwrap(), [output]),
            ])
        });
    let config = glib::VariantDict::new(None);
    if props.lookup::<bool>("supports-changing-layout-mode")? == Some(true)
        && let Some(mode) = props.lookup_value("layout-mode", Some(VariantTy::UINT32))
    {
        config.insert_value("layout-mode", &mode);
    }
    let args = Variant::tuple_from_iter([
        state.child_value(0),
        1u32.to_variant(), // temporary
        Variant::array_from_iter_with_type(VariantTy::new("(iiduba(ssa{sv}))").unwrap(), layout),
        config.end(),
    ]);
    call(
        bus,
        DISPLAY,
        DISPLAY_PATH,
        DISPLAY,
        "ApplyMonitorsConfig",
        Some(&args),
        "()",
    )?;
    Ok(())
}

pub enum Capture<'a> {
    Virtual,
    Mirror(&'a Primary),
    Extended(&'a Primary),
}

fn adjacent(
    (x, y, w, h): (i32, i32, i32, i32),
    (u, v, s, t): (i32, i32, i32, i32),
) -> Option<Side> {
    if y < v + t && v < y + h {
        if x + w == u {
            return Some(Side::Left);
        }
        if u + s == x {
            return Some(Side::Right);
        }
    }
    if x < u + s && u < x + w {
        if y + h == v {
            return Some(Side::Top);
        }
        if v + t == y {
            return Some(Side::Bottom);
        }
    }
    None
}

pub struct Monitor {
    bus: gio::DBusConnection,
    pub(crate) rd_path: String,
    stream_path: String,
    physical: Option<(String, Primary)>,
    placed: Option<Side>,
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
        position: Option<Side>,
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
        let placement = position.and_then(|side| Some((side, single_output(bus)?)));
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
        // The virtual output exists from Start on. Place it before recording the
        // primary: Mutter closes a monitor's stream when its origin moves, which
        // would leave no target for pointer input.
        let placed =
            placement.and_then(
                |(side, original)| match place_new_output(bus, &original, side) {
                    Ok(()) => Some(side),
                    Err(e) => {
                        log::warn!("keeping GNOME's monitor layout: {e}");
                        None
                    }
                },
            );

        // Absolute pointer input needs a stream path, not a started stream. Only
        // the virtual monitor has a PipeWire consumer and an encoder.
        let physical = if let Capture::Extended(primary) = capture {
            let options = glib::VariantDict::new(None);
            let args = Variant::tuple_from_iter([primary.connector.to_variant(), options.end()]);
            match call(
                bus,
                SC_BUS,
                &sc_path,
                SC_SESSION,
                "RecordMonitor",
                Some(&args),
                "(o)",
            ) {
                Ok(reply) => Some((object_path(&reply), primary.clone())),
                Err(_) => {
                    log::warn!("physical pointer target unavailable");
                    None
                }
            }
        } else {
            None
        };
        let vm = Monitor {
            bus: bus.clone(),
            rd_path,
            stream_path,
            physical,
            placed,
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

    pub fn physical(&self) -> Option<&Primary> {
        self.physical.as_ref().map(|(_, p)| p)
    }

    /// The requested placement, if Mutter accepted it.
    pub fn placed(&self) -> Option<Side> {
        self.placed
    }

    pub fn layout(&self, width: u32, height: u32) -> Option<Side> {
        let primary = self.physical()?;
        let monitors = Primary::state(&self.bus).ok()?.child_value(2);
        if monitors.n_children() != 2 {
            return None;
        }
        let (mut main, mut other) = (None, None);
        for m in monitors.iter() {
            let specs = m.child_value(5);
            if specs.n_children() != 1 {
                return None;
            }
            let scale = m.child_get::<f64>(2);
            if !scale.is_finite() || scale < 0.25 {
                return None;
            }
            let rect = |w: u32, h: u32| {
                (
                    m.child_get::<i32>(0),
                    m.child_get::<i32>(1),
                    (f64::from(w) / scale).round() as i32,
                    (f64::from(h) / scale).round() as i32,
                )
            };
            if specs.child_value(0).child_get::<String>(0) == primary.connector {
                main = Some(rect(primary.width, primary.height));
            } else {
                other = Some(rect(width, height));
            }
        }
        adjacent(main?, other?)
    }

    pub fn primary_motion(&self, x: f64, y: f64) {
        if let Some((path, primary)) = &self.physical
            && (0.0..f64::from(primary.width)).contains(&x)
            && (0.0..f64::from(primary.height)).contains(&y)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placing_a_second_monitor_maps_the_return_edge() {
        let (main, extra) = ((1920, 1080), (1280, 720));
        for (side, back) in [
            (Side::Left, Side::Right),
            (Side::Right, Side::Left),
            (Side::Top, Side::Bottom),
            (Side::Bottom, Side::Top),
        ] {
            let [(x, y), (u, v)] = origins(side, main, extra);
            assert_eq!(
                adjacent((x, y, main.0, main.1), (u, v, extra.0, extra.1)),
                Some(back)
            );
        }
    }

    #[test]
    fn layout_uses_touching_edges() {
        let local = (0, 0, 1280, 720);
        assert_eq!(adjacent((-1920, -200, 1920, 1080), local), Some(Side::Left));
        assert_eq!(adjacent((1280, 42, 1200, 700), local), Some(Side::Right));
        assert_eq!(adjacent((0, -600, 900, 600), local), Some(Side::Top));
        assert_eq!(adjacent((12, 720, 800, 600), local), Some(Side::Bottom));
        assert_eq!(adjacent((1280, 720, 1200, 700), local), None);
        assert_eq!(adjacent(local, local), None);
    }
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
