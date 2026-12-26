//! The desktop's monitor layout, read and changed through DisplayConfig.

use super::call;
use crate::proto::{Rect, Screen, Side};
use anyhow::{Context, ensure};
use gtk4::gio;
use gtk4::gio::prelude::*;
use gtk4::glib::{self, Variant, VariantTy};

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
    /// `physical` is DisplayConfig's layout mode in which logical sizes are
    /// in pixels, not divided by the scale.
    fn read(state: &Variant, logical: Variant, physical: bool) -> anyhow::Result<Self> {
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
        Ok(Self {
            screen,
            refresh,
            logical,
            mode,
            properties: output.child_value(2),
        })
    }

    /// Connector, vendor, product and serial.
    pub(super) fn spec(&self) -> Variant {
        self.logical.child_value(5).child_value(0)
    }

    fn cloned(&self) -> bool {
        self.logical.child_value(5).n_children() != 1
    }

    /// Whether mode, scale and orientation are the same.
    pub(super) fn same_mode(&self, other: &Self) -> bool {
        self.mode.child_value(0) == other.mode.child_value(0)
            && self.logical.child_value(2) == other.logical.child_value(2)
            && self.logical.child_value(3) == other.logical.child_value(3)
    }

    /// The ApplyMonitorsConfig entry that moves this output to `area` and
    /// keeps everything else.
    fn moved_to(&self, area: Rect) -> Variant {
        let current = glib::VariantDict::new(Some(&self.properties));
        let options = glib::VariantDict::new(None);
        for key in ["color-mode", "rgb-range"] {
            if let Some(value) = current.lookup_value(key, Some(VariantTy::UINT32)) {
                options.insert_value(key, &value);
            }
        }
        // Leaving this out turns underscanning off.
        if let Ok(Some(on)) = current.lookup::<bool>("is-underscanning") {
            options.insert_value("underscanning", &on.to_variant());
        }
        let monitor = Variant::tuple_from_iter([
            self.spec().child_value(0),
            self.mode.child_value(0),
            options.end(),
        ]);
        Variant::tuple_from_iter([
            area.x.to_variant(),
            area.y.to_variant(),
            self.logical.child_value(2),
            self.logical.child_value(3),
            self.logical.child_value(4),
            Variant::array_from_iter_with_type(VariantTy::new("(ssa{sv})").unwrap(), [monitor]),
        ])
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
            outputs.push(Output::read(&state, logical, physical)?);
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

    pub(super) fn find(&self, spec: &Variant) -> Option<&Output> {
        self.outputs.iter().find(|o| o.spec() == *spec)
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
    pub(super) fn added(&self, before: &Self) -> Option<&Output> {
        if self.outputs.len() != before.outputs.len() + 1
            || !before
                .outputs
                .iter()
                .all(|b| self.find(&b.spec()).is_some())
        {
            return None;
        }
        self.outputs
            .iter()
            .find(|o| o.remote() && !o.cloned() && before.find(&o.spec()).is_none())
    }

    /// Only translate the existing layout as a unit. Never change relative
    /// positions, scale, orientation, mode, or the primary monitor.
    pub(super) fn place(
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
            ensure!(!o.cloned(), "cloned output");
            if o.spec() == extra.spec() {
                areas.push(beside(main.screen.area, o.screen.area, side));
            } else {
                let old = before.find(&o.spec()).context("monitor changed")?;
                ensure!(
                    !old.cloned() && old.screen.primary == o.screen.primary && old.same_mode(o),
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
        let layout = self
            .outputs
            .iter()
            .zip(areas)
            .map(|(o, area)| o.moved_to(area));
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
