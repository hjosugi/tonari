//! A virtual or mirrored monitor plus input injection through mutter's D-Bus API.
//!
//! This is the private API gnome-remote-desktop uses. Mutter ties every
//! session to the D-Bus connection that created it, so the monitor goes away
//! by itself if this process dies.

use crate::proto::{Desktop, Rect, Screen, Side};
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

/// One logical monitor. Keep Mutter's monitor spec private (it includes a
/// serial number). Only send the connector and geometry to an allowed peer.
#[derive(Debug, Clone)]
pub struct Output {
    pub screen: Screen,
    refresh: f64,
    logical: Variant,
    mode: Variant,
    properties: Variant,
}

impl Output {
    fn spec(&self) -> Variant {
        self.logical.child_value(5).child_value(0)
    }

    fn remote(&self) -> bool {
        self.logical.child_value(5).iter().any(|s| {
            s.child_get::<String>(1) == "MetaVendor"
                && s.child_get::<String>(2) == "Virtual remote monitor"
        })
    }

    pub fn fit(&self, width: u32, height: u32) -> (u32, u32, f64) {
        let s = &self.screen;
        let scale = (f64::from(width) / f64::from(s.width))
            .min(f64::from(height) / f64::from(s.height))
            .min(1.);
        let even = |n| ((f64::from(n) * scale).round() as u32 & !1).max(2);
        (even(s.width), even(s.height), self.refresh)
    }
}

pub struct Snapshot {
    state: Variant,
    outputs: Vec<Output>,
}

impl Snapshot {
    pub fn current(bus: &gio::DBusConnection) -> anyhow::Result<Self> {
        let state = call(
            bus,
            DISPLAY,
            DISPLAY_PATH,
            DISPLAY,
            "GetCurrentState",
            None,
            "(ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})",
        )?;
        let props = glib::VariantDict::new(Some(&state.child_value(3)));
        let physical = props.lookup::<u32>("layout-mode")? == Some(2);
        let mut outputs = Vec::new();
        for logical in state.child_value(2).iter() {
            let specs = logical.child_value(5);
            ensure!(specs.n_children() > 0, "empty logical monitor");
            let spec = specs.child_value(0);
            let output = state
                .child_value(1)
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
            let mut width = u32::try_from(mode.child_get::<i32>(1))?;
            let mut height = u32::try_from(mode.child_get::<i32>(2))?;
            if logical.child_get::<u32>(3) % 2 != 0 {
                std::mem::swap(&mut width, &mut height);
            }
            let refresh = mode.child_get::<f64>(3);
            let scale = if physical {
                1.
            } else {
                logical.child_get::<f64>(2)
            };
            ensure!(
                scale.is_finite()
                    && scale > 0.
                    && refresh.is_finite()
                    && refresh > 0.
                    && width >= 64
                    && height >= 64,
                "invalid output mode"
            );
            let area = Rect {
                x: logical.child_get(0),
                y: logical.child_get(1),
                w: (f64::from(width) / scale).round() as i32,
                h: (f64::from(height) / scale).round() as i32,
            };
            ensure!(area.valid(), "invalid screen geometry");
            let screen = Screen {
                connector: spec.child_get(0),
                area,
                width,
                height,
                primary: logical.child_get(4),
            };
            outputs.push(Output {
                screen,
                refresh,
                logical,
                mode,
                properties: output.child_value(2),
            });
        }
        // Stable numbering within this snapshot, independent of D-Bus enumeration.
        outputs.sort_by_key(|o| (o.screen.area.x, o.screen.area.y));
        Ok(Self { state, outputs })
    }

    pub fn physical(&self, multi: bool) -> impl Iterator<Item = &Output> {
        self.outputs
            .iter()
            .filter(move |o| !o.remote() && (multi || o.screen.primary))
    }

    pub fn screens(&self, multi: bool) -> Vec<Screen> {
        self.physical(multi).map(|o| o.screen.clone()).collect()
    }

    pub fn select(&self, name: Option<&str>, multi: bool) -> anyhow::Result<&Output> {
        self.physical(multi)
            .find(|o| name.map_or(o.screen.primary, |n| n == o.screen.connector))
            .context("requested monitor is inactive or not shared")
    }

    // Diff the complete specs, including serial. Neither enumeration order nor
    // a Meta-* connector alone identifies the monitor belonging to this call.
    fn added(&self, before: &Self) -> Option<&Output> {
        if self.outputs.len() != before.outputs.len() + 1
            || !before
                .outputs
                .iter()
                .all(|b| self.outputs.iter().any(|o| o.spec() == b.spec()))
        {
            return None;
        }
        self.outputs.iter().find(|o| {
            o.remote()
                && o.logical.child_value(5).n_children() == 1
                && !before.outputs.iter().any(|b| b.spec() == o.spec())
        })
    }

    /// Only translate the existing layout as a unit. Never change relative
    /// positions, scale, orientation, mode, or the primary monitor.
    fn place(
        &self,
        bus: &gio::DBusConnection,
        before: &Self,
        extra: &Output,
        anchor: Option<&str>,
        side: Side,
    ) -> anyhow::Result<()> {
        for output in self.state.child_value(1).iter() {
            let props = glib::VariantDict::new(Some(&output.child_value(2)));
            ensure!(
                props.lookup::<bool>("is-for-lease")? != Some(true),
                "leased display"
            );
        }
        let main = before.select(anchor, true)?;
        let mut areas = Vec::new();
        for o in &self.outputs {
            ensure!(o.logical.child_value(5).n_children() == 1, "cloned output");
            if o.spec() == extra.spec() {
                areas.push(beside(main.screen.area, o.screen.area, side));
            } else {
                let old = before
                    .outputs
                    .iter()
                    .find(|b| b.spec() == o.spec())
                    .context("monitor changed")?;
                ensure!(
                    old.logical.child_value(5).n_children() == 1
                        && old.screen.primary == o.screen.primary
                        && old.mode.child_value(0) == o.mode.child_value(0)
                        && old.logical.child_value(2) == o.logical.child_value(2)
                        && old.logical.child_value(3) == o.logical.child_value(3),
                    "layout changed"
                );
                areas.push(old.screen.area);
            }
        }
        normalize(&mut areas)?;
        if self
            .outputs
            .iter()
            .zip(&areas)
            .all(|(o, area)| o.screen.area == *area)
        {
            return Ok(());
        }
        let layout = self.outputs.iter().zip(areas).map(|(o, area)| {
            let current = glib::VariantDict::new(Some(&o.properties));
            let options = glib::VariantDict::new(None);
            for key in ["color-mode", "rgb-range"] {
                if let Some(value) = current.lookup_value(key, Some(VariantTy::UINT32)) {
                    options.insert_value(key, &value);
                }
            }
            if let Ok(Some(on)) = current.lookup::<bool>("is-underscanning") {
                options.insert_value("underscanning", &on.to_variant());
            }
            let monitor = Variant::tuple_from_iter([
                o.spec().child_value(0),
                o.mode.child_value(0),
                options.end(),
            ]);
            Variant::tuple_from_iter([
                area.x.to_variant(),
                area.y.to_variant(),
                o.logical.child_value(2),
                o.logical.child_value(3),
                o.logical.child_value(4),
                Variant::array_from_iter_with_type(VariantTy::new("(ssa{sv})").unwrap(), [monitor]),
            ])
        });
        let props = glib::VariantDict::new(Some(&self.state.child_value(3)));
        let config = glib::VariantDict::new(None);
        if props.lookup::<bool>("supports-changing-layout-mode")? == Some(true)
            && let Some(mode) = props.lookup_value("layout-mode", Some(VariantTy::UINT32))
        {
            config.insert_value("layout-mode", &mode);
        }
        let args = Variant::tuple_from_iter([
            self.state.child_value(0),
            1u32.to_variant(), // temporary
            Variant::array_from_iter_with_type(
                VariantTy::new("(iiduba(ssa{sv}))").unwrap(),
                layout,
            ),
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
}

fn beside(target: Rect, mut extra: Rect, side: Side) -> Rect {
    extra.x = target.x;
    extra.y = target.y;
    match side {
        Side::Left => extra.x -= extra.w,
        Side::Right => extra.x += target.w,
        Side::Top => extra.y -= extra.h,
        Side::Bottom => extra.y += target.h,
    }
    extra
}

fn normalize(areas: &mut [Rect]) -> anyhow::Result<()> {
    let x = areas.iter().map(|r| r.x).min().context("no outputs")?;
    let y = areas.iter().map(|r| r.y).min().unwrap();
    for (i, r) in areas.iter().enumerate() {
        ensure!(
            !areas[..i].iter().any(|p| p.overlaps(*r)),
            "position already occupied"
        );
    }
    for r in areas {
        r.x -= x;
        r.y -= y;
    }
    Ok(())
}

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
                    && old.logical.child_value(2) == output.logical.child_value(2)
                    && old.logical.child_value(3) == output.logical.child_value(3)
                    && old.mode.child_value(0) == output.mode.child_value(0)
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
        let view = state
            .outputs
            .iter()
            .find(|o| o.spec() == *extra)?
            .screen
            .area;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_preserves_offsets_and_rejects_occupied_space() {
        let main = Rect {
            x: 0,
            y: 120,
            w: 1920,
            h: 1080,
        };
        let other = Rect {
            x: 1920,
            y: 0,
            w: 900,
            h: 1600,
        };
        for side in [Side::Left, Side::Top, Side::Bottom, Side::Right] {
            let mut areas = [main, other, beside(main, main, side)];
            if side == Side::Right {
                assert!(normalize(&mut areas).is_err());
            } else {
                normalize(&mut areas).unwrap();
                assert_eq!(areas[2].adjacent_to(areas[0]), Some(side));
                assert_eq!(areas[1].x - areas[0].x, 1920);
                assert_eq!(areas[0].y - areas[1].y, 120);
            }
        }
        assert_eq!(beside(other, main, Side::Right).x, 2820);
        assert_eq!(
            Rect {
                x: 1920,
                y: 1200,
                ..main
            }
            .adjacent_to(main),
            None
        );
    }

    #[test]
    fn mirror_preserves_aspect_ratio_and_never_upscales() {
        let output = Output {
            screen: Screen {
                connector: "test".into(),
                area: Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1080,
                },
                width: 1920,
                height: 1080,
                primary: true,
            },
            refresh: 60.,
            logical: ().to_variant(),
            mode: ().to_variant(),
            properties: ().to_variant(),
        };
        assert_eq!(output.fit(1280, 800), (1280, 720, 60.0));
        assert_eq!(output.fit(3840, 2160), (1920, 1080, 60.0));
        assert_eq!(output.fit(800, 600), (800, 450, 60.0));
    }
}
