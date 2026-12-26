//! Logical coordinates only. The portal takes inclusive endpoints but neither
//! desktop contains the pixel at the right/bottom end of a rectangle.
use super::edge::Target;
use crate::proto::{Desktop, Msg, Rect, Side};

type Point = (f64, f64);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Route {
    side: Side,
    view: Rect,
    remote: Rect,
    screen: Option<usize>,
    auto: bool,
}

fn vertical(side: Side) -> bool {
    matches!(side, Side::Left | Side::Right)
}

fn span(r: Rect, side: Side) -> (i32, i32) {
    if vertical(side) {
        (r.y, r.h)
    } else {
        (r.x, r.w)
    }
}

fn along(p: Point, side: Side) -> f64 {
    if vertical(side) { p.1 } else { p.0 }
}

impl Target {
    pub(super) fn routes(&self, manual: Option<Side>, anchor: Option<&str>) -> Vec<Route> {
        if let Some(d) = &self.desktop {
            if manual.is_none() {
                return d
                    .screens
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| {
                        Some(Route {
                            side: s.area.adjacent_to(d.view)?,
                            view: d.view,
                            remote: s.area,
                            screen: Some(i),
                            auto: true,
                        })
                    })
                    .collect();
            }
            if let Some((i, screen)) = d
                .screens
                .iter()
                .enumerate()
                .find(|(_, s)| anchor.map_or(s.primary, |name| s.connector == name))
            {
                return vec![Route {
                    side: manual.unwrap(),
                    view: screen.area,
                    remote: screen.area,
                    screen: Some(i),
                    auto: false,
                }];
            }
            return Vec::new();
        }
        let area = Rect {
            x: 0,
            y: 0,
            w: self.width as i32,
            h: self.height as i32,
        };
        manual
            .or(self.side)
            .map(|side| Route {
                side,
                view: area,
                remote: area,
                screen: None,
                auto: false,
            })
            .into_iter()
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Boundary {
    zone: Rect,
    route: Route,
    start: i32,
    end: i32,
}

impl Boundary {
    fn line(self) -> i32 {
        let z = self.zone;
        match self.route.side {
            Side::Left => z.x,
            Side::Right => z.x + z.w,
            Side::Top => z.y,
            Side::Bottom => z.y + z.h,
        }
    }

    pub fn segment(self) -> (i32, i32, i32, i32) {
        if vertical(self.route.side) {
            (self.line(), self.start, self.line(), self.end - 1)
        } else {
            (self.start, self.line(), self.end - 1, self.line())
        }
    }

    fn position(self, cursor: (f32, f32)) -> Point {
        let side = self.route.side;
        let (z, size) = span(self.zone, side);
        let (v, length) = span(self.route.view, side);
        let t = along((cursor.0.into(), cursor.1.into()), side)
            .clamp(self.start.into(), (self.end - 1).into());
        let value = f64::from(v) + (t - f64::from(z)) * f64::from(length) / f64::from(size);
        let r = self.route.remote;
        match side {
            Side::Left => ((r.x + r.w).into(), value),
            Side::Right => (r.x.into(), value),
            Side::Top => (value, (r.y + r.h).into()),
            Side::Bottom => (value, r.y.into()),
        }
    }

    fn local(self, point: Point) -> Point {
        let side = self.route.side;
        let (z, size) = span(self.zone, side);
        let (v, length) = span(self.route.view, side);
        let offset = (along(point, side) - f64::from(v)) * f64::from(size) / f64::from(length);
        let t = (f64::from(z) + offset).clamp(self.start.into(), (self.end - 1).into());
        let l = f64::from(self.line());
        match side {
            Side::Left => (l + 3., t),
            Side::Right => (l - 3., t),
            Side::Top => (t, l + 3.),
            Side::Bottom => (t, l - 3.),
        }
    }
}

/// Subtract *every* adjacent local screen before intersecting with each
/// remote neighbour. A stair-step or T junction may leave several spans.
pub(super) fn boundaries(zones: &[Rect], routes: &[Route], protect: bool) -> Vec<Boundary> {
    let mut result = Vec::new();
    for &route in routes {
        let side = route.side;
        for &zone in zones {
            let (z, size) = span(zone, side);
            let mut exposed = vec![(z, z + size)];
            for &other in zones {
                if other.adjacent_to(zone) != Some(side) {
                    continue;
                }
                let (lo, len) = span(other, side);
                exposed = exposed
                    .into_iter()
                    .flat_map(|(a, b)| [(a, b.min(lo)), (a.max(lo + len), b)])
                    .filter(|(a, b)| a < b)
                    .collect();
            }
            let (v, length) = span(route.view, side);
            let (r, extent) = span(route.remote, side);
            let project = |n: i32| {
                z + (f64::from((n - v).clamp(0, length)) * f64::from(size) / f64::from(length))
                    .ceil() as i32
            };
            for (a, b) in exposed {
                let margin = if protect { 48.min((b - a) / 4) } else { 0 };
                let start = (a + margin).max(project(r));
                let end = (b - margin).min(project(r + extent));
                // Identical endpoints don't identify a horizontal/vertical line.
                if end - start >= 2 {
                    let border = Boundary {
                        zone,
                        route,
                        start,
                        end,
                    };
                    if !result.contains(&border) {
                        result.push(border);
                    }
                }
            }
        }
    }
    result
}

pub(super) struct Crossing {
    pub id: Option<u32>,
    pub border: Boundary,
    pub point: Point,
    screen: Option<usize>,
    pressure: f64,
    pub active: bool,
}

impl Crossing {
    pub fn new(id: Option<u32>, border: Boundary, cursor: (f32, f32)) -> Self {
        Self {
            id,
            border,
            point: border.position(cursor),
            screen: border.route.screen,
            pressure: 0.,
            active: false,
        }
    }

    pub fn release(&self) -> Point {
        self.border.local(self.point)
    }

    pub fn motion(
        &mut self,
        dx: f64,
        dy: f64,
        desk: Option<&Desktop>,
        borders: &[Boundary],
    ) -> bool {
        let b = self.border;
        if !dx.is_finite() || !dy.is_finite() {
            return true;
        }
        if !self.active {
            self.pressure += match b.route.side {
                Side::Left => -dx,
                Side::Right => dx,
                Side::Top => -dy,
                Side::Bottom => dy,
            };
            if self.pressure < 0. {
                return true;
            }
            if self.pressure < 24. {
                return false;
            }
            self.active = true;
        }
        let dx = dx * f64::from(b.route.view.w) / f64::from(b.zone.w);
        let dy = dy * f64::from(b.route.view.h) / f64::from(b.zone.h);
        if b.route.auto
            && let Some(d) = desk
        {
            return self.walk(d, (dx, dy), borders);
        }
        let r = b.route.remote;
        let x = self.point.0 + dx;
        let y = self.point.1 + dy;
        self.point = (
            x.clamp(r.x.into(), (r.x + r.w).into()),
            y.clamp(r.y.into(), (r.y + r.h).into()),
        );
        match b.route.side {
            Side::Left => x >= (r.x + r.w).into(),
            Side::Right => x <= r.x.into(),
            Side::Top => y >= (r.y + r.h).into(),
            Side::Bottom => y <= r.y.into(),
        }
    }

    /// Follow the movement through touching screens, even if a fast event
    /// crosses more than one. A gap is a wall, never a jump to a distant output.
    fn walk(&mut self, d: &Desktop, (mut dx, mut dy): Point, borders: &[Boundary]) -> bool {
        for _ in 0..=d.screens.len() + 1 {
            let i = self.screen.unwrap();
            let r = d.screens[i].area;
            let (x, y) = self.point;
            let hit = |p: f64, delta: f64, lo: i32, size: i32| {
                if delta == 0. {
                    return f64::INFINITY;
                }
                let end = if delta > 0. { lo + size } else { lo };
                ((f64::from(end) - p) / delta).max(0.)
            };
            let tx = hit(x, dx, r.x, r.w);
            let ty = hit(y, dy, r.y, r.h);
            let t = tx.min(ty);
            if t > 1. {
                self.point = (x + dx, y + dy);
                return false;
            }
            let side = if tx <= ty {
                if dx > 0. { Side::Right } else { Side::Left }
            } else if dy > 0. {
                Side::Bottom
            } else {
                Side::Top
            };
            self.point = (x + t * dx, y + t * dy);
            dx *= 1. - t;
            dy *= 1. - t;
            let touches = |other: Rect| {
                let (a, n) = span(other, side);
                other.adjacent_to(r) == Some(side)
                    && (f64::from(a)..f64::from(a + n)).contains(&along(self.point, side))
            };
            if touches(d.view) {
                // Return on the same local output. When the host connects on
                // several sides, choose the matching shared part of that edge.
                if let Some(border) = borders
                    .iter()
                    .filter(|b| {
                        b.zone == self.border.zone
                            && b.route.screen == Some(i)
                            && b.route.side == r.adjacent_to(d.view).unwrap()
                    })
                    .min_by(|a, b| {
                        let distance = |b: &Boundary| {
                            let pos = b.local(self.point);
                            let projected = b.position((pos.0 as f32, pos.1 as f32));
                            (along(projected, side) - along(self.point, side)).abs()
                        };
                        distance(a).total_cmp(&distance(b))
                    })
                {
                    self.border = *border;
                    return true;
                }
            }
            if let Some(next) = d.screens.iter().position(|s| touches(s.area)) {
                self.screen = Some(next);
            } else if vertical(side) {
                dx = 0.;
            } else {
                dy = 0.;
            }
        }
        false
    }

    pub fn message(&self, target: &Target) -> Msg {
        let pixel = |v: f64, origin: i32, len: i32, pixels: u32| {
            ((v - f64::from(origin)) * f64::from(pixels) / f64::from(len))
                .clamp(0., f64::from(pixels - 1))
        };
        if let (Some(d), Some(i)) = (&target.desktop, self.screen) {
            let s = &d.screens[i];
            Msg::ScreenMotion {
                monitor: s.connector.clone(),
                x: pixel(self.point.0, s.area.x, s.area.w, s.width),
                y: pixel(self.point.1, s.area.y, s.area.h, s.height),
            }
        } else {
            let r = self.border.route.remote;
            let x = pixel(self.point.0, r.x, r.w, target.width);
            let y = pixel(self.point.1, r.y, r.h, target.height);
            if target.mirror {
                Msg::Motion { x, y }
            } else {
                Msg::PrimaryMotion { x, y }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Screen;
    use Side::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    fn manual(side: Side) -> Target {
        Target {
            side: Some(side),
            width: 1280,
            height: 800,
            mirror: false,
            desktop: None,
        }
    }
    fn target(view: Rect, others: &[Rect]) -> Target {
        let screens = others
            .iter()
            .enumerate()
            .map(|(i, &area)| Screen {
                connector: format!("DP-{i}"),
                primary: i == 0,
                area,
                width: area.w as u32 * 2,
                height: area.h as u32 * 2,
            })
            .collect();
        let desktop = Desktop { view, screens };
        assert!(desktop.valid());
        Target {
            side: None,
            desktop: Some(desktop),
            ..manual(Left)
        }
    }
    #[test]
    fn all_edges_require_pressure_and_return_on_original_monitor() {
        let z = rect(-1280, -200, 1280, 800);
        for (side, x, y, expected) in [
            (Left, -1., 0., (-1277., 200.)),
            (Right, 1., 0., (-3., 200.)),
            (Top, 0., -1., (-640., -197.)),
            (Bottom, 0., 1., (-640., 597.)),
        ] {
            let t = manual(side);
            let gates = boundaries(&[z], &t.routes(None, None), true);
            let start = || Crossing::new(Some(1), gates[0], (-640., 200.));
            let mut s = start();
            assert!(s.motion(-x, -y, None, &gates));
            let mut s = start();
            assert!(!s.motion(x * 5., y * 5., None, &gates));
            assert!(!s.active);
            assert!(!s.motion(x * 20., y * 20., None, &gates));
            assert!(s.active);
            assert!(!s.motion(x * 3000., y * 3000., None, &gates));
            assert!(s.motion(-x * 3000., -y * 3000., None, &gates));
            assert_eq!(s.release(), expected);
        }
    }

    #[test]
    fn protect_corners_without_rescaling_and_keep_legacy_primary_motion() {
        let t = manual(Left);
        let gates = boundaries(&[rect(-100, -400, 1280, 800)], &t.routes(None, None), true);
        assert_eq!(gates[0].segment(), (-100, -352, -100, 351));
        let mut s = Crossing::new(None, gates[0], (-160., -352.));
        assert!(!s.motion(-32., 40., None, &gates));
        assert_eq!(s.message(&t), Msg::PrimaryMotion { x: 1248., y: 88. });
        assert!(s.motion(54., 0., None, &gates));
        assert_eq!(s.release(), (-97., -312.));
        let gates = boundaries(&[rect(-100, -400, 1280, 64)], &t.routes(None, None), true);
        assert_eq!(gates[0].segment(), (-100, -384, -100, -353));
    }

    #[test]
    fn local_stepped_edges_never_capture_internal_seams() {
        let zones = [
            rect(0, 0, 800, 1200),
            rect(-600, 100, 600, 400),
            rect(-600, 700, 600, 500),
        ];
        let segments = |side| {
            boundaries(&zones, &manual(side).routes(None, None), false)
                .into_iter()
                .map(|b| b.segment())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            segments(Left),
            vec![
                (0, 0, 0, 99),
                (0, 500, 0, 699),
                (-600, 100, -600, 499),
                (-600, 700, -600, 1199)
            ]
        );
        assert_eq!(segments(Right), vec![(800, 0, 800, 1199)]);
        let flipped = zones.map(|r| rect(r.y, r.x, r.h, r.w));
        let gates = boundaries(&flipped, &manual(Top).routes(None, None), false);
        assert_eq!(gates[1].segment(), (500, 0, 699, 0));
        let gates = boundaries(&flipped, &manual(Bottom).routes(None, None), false);
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0].segment(), (0, 800, 1199, 800));
    }

    #[test]
    fn auto_maps_actual_overlap_split_across_two_host_displays_and_another_side() {
        let t = target(
            rect(0, 100, 1000, 800),
            &[
                rect(-500, 0, 500, 400),
                rect(-500, 400, 500, 300),
                rect(0, 900, 500, 400),
            ],
        );
        let z = rect(-800, 200, 2000, 1600);
        let gates = boundaries(&[z], &t.routes(None, None), false);
        assert_eq!(gates.len(), 3);
        assert_eq!(gates[0].segment(), (-800, 200, -800, 799));
        assert_eq!(gates[1].segment(), (-800, 800, -800, 1399));
        assert_eq!(gates[2].segment(), (-800, 1800, 199, 1800));
        let desk = t.desktop.as_ref();
        let mut s = Crossing::new(Some(1), gates[0], (-800., 700.));
        assert!(!s.motion(-60., 0., desk, &gates));
        assert_eq!(
            s.message(&t),
            Msg::ScreenMotion {
                monitor: "DP-0".into(),
                x: 940.,
                y: 700.
            }
        );
        assert!(!s.motion(0., 200., desk, &gates));
        assert_eq!(
            s.message(&t),
            Msg::ScreenMotion {
                monitor: "DP-1".into(),
                x: 940.,
                y: 100.
            }
        );
        assert!(s.motion(80., 0., desk, &gates));
        assert_eq!(s.release(), (-797., 900.));
        let mut s = Crossing::new(None, gates[2], (0., 1801.));
        assert!(!s.motion(0., 50., desk, &gates));
        assert_eq!(
            s.message(&t),
            Msg::ScreenMotion {
                monitor: "DP-2".into(),
                x: 800.,
                y: 50.
            }
        );
        assert!(s.motion(0., -60., desk, &gates));
        assert_eq!(s.release(), (0., 1797.));
    }

    #[test]
    fn fast_events_traverse_neighbours_but_stop_at_gaps() {
        let view = rect(0, 0, 800, 600);
        let t = target(
            view,
            &[
                rect(800, 0, 200, 600),
                rect(1000, 0, 200, 600),
                rect(1200, 0, 200, 600),
                rect(1410, 0, 800, 600),
            ],
        );
        let gates = boundaries(&[view], &t.routes(None, None), false);
        let mut s = Crossing::new(None, gates[0], (820., 300.));
        let d = t.desktop.as_ref();
        assert!(!s.motion(900., 0., d, &gates));
        assert_eq!(
            s.message(&t),
            Msg::ScreenMotion {
                monitor: "DP-2".into(),
                x: 399.,
                y: 600.
            }
        );
        assert!(s.motion(-1000., 0., d, &gates));
        assert_eq!(s.release(), (797., 300.));
        assert!(t.routes(Some(Left), Some("missing")).is_empty());
        assert_eq!(t.routes(Some(Left), Some("DP-1"))[0].screen, Some(1));
    }
}
