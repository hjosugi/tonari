//! The desktop portal owns the local pointer barrier. Forward events only
//! during an activation for the configured edge of a connected peer.
use super::{Client, Msg};
use crate::proto::Side;
use anyhow::{Context, ensure};
use ashpd::desktop::input_capture::{
    ActivatedBarrier, Barrier, BarrierID, Capabilities, CreateSessionOptions, InputCapture,
    ReleaseOptions, StartOptions,
};
use futures_util::{FutureExt, StreamExt, select_biased};
use gtk4::glib;
use gtk4::prelude::GtkWindowExt;
use reis::{
    ei,
    event::{DeviceCapability as Cap, EiEvent as Event},
};
use std::{cell::RefCell, os::unix::net::UnixStream, rc::Weak, time::Duration};

type Owner = Weak<RefCell<Client>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub side: Option<Side>,
    pub width: u32,
    pub height: u32,
    pub mirror: bool,
}

/// A fullscreen mirror already maps this whole screen onto the peer's, so
/// crossing its edge would only throw the pointer to the opposite side. An
/// extended monitor continues onto the peer's own screen there.
fn switchable(target: Target, fullscreen: bool) -> bool {
    !(target.mirror && fullscreen)
}

impl Client {
    pub(super) fn sync_edge(&mut self) {
        let wanted = self
            .layout
            .filter(|target| {
                self.opts.edge
                    && !self.opts.view_only
                    && !self.quitting
                    && self.receiver.is_some()
                    && switchable(*target, self.window.is_fullscreen())
            })
            .and_then(|target| {
                self.opts
                    .side
                    .or(target.side)
                    .map(|side| (target, side, self.opts.protect_corners))
            });
        if self.edge_running == wanted {
            return;
        }
        if let Some(task) = self.edge_task.take() {
            task.abort();
        }
        self.leave_peer();
        self.edge_ready = false;
        self.edge_running = wanted;
        if let Some((target, side, protect)) = wanted {
            let weak = self.weak.clone();
            self.edge_task = Some(glib::spawn_future_local(async move {
                let result = capture(&weak, target, side, protect).await;
                if let Some(client) = weak.upgrade() {
                    let mut c = client.borrow_mut();
                    c.leave_peer();
                    c.edge_ready = false;
                    c.edge_running = None;
                    if let Err(e) = result {
                        log::warn!("screen edge unavailable: {e}");
                    }
                    c.notice(
                        "画面端の切り替えを停止しました。設定で入力共有の許可を確認してください",
                    );
                }
            }));
        }
    }

    fn enter_peer(&mut self) {
        self.leave_video();
        self.on_peer = true;
        self.focus_changed();
        if self.hidden {
            if self.supports_input_only {
                self.send(&Msg::InputOnly);
            } else {
                self.send(&Msg::Resume);
            }
        }
    }

    fn leave_peer(&mut self) {
        if !self.on_peer {
            return;
        }
        self.release_remote();
        self.on_peer = false;
        self.pointer = (-1., -1.);
        if self.hidden {
            self.send(&Msg::Pause);
        }
        self.focus_changed();
    }

    fn peer_input(&mut self, event: Event) -> bool {
        match event {
            Event::KeyboardKey(k) => {
                let pressed = k.state == ei::keyboard::KeyState::Press;
                let held = |l, r| self.keys.contains(l) || self.keys.contains(r);
                if pressed
                    && ((k.key == 32 && held(29, 97) && held(56, 100) && held(42, 54))
                        || (k.key == 1 && held(125, 126)))
                {
                    return true;
                }
                if self.keys.update(k.key, pressed) {
                    self.send(&Msg::Key {
                        k: k.key,
                        p: pressed,
                    });
                }
            }
            Event::Button(b) => {
                let pressed = b.state == ei::button::ButtonState::Press;
                if self.buttons.update(b.button, pressed) {
                    self.send(&Msg::Button {
                        b: b.button,
                        p: pressed,
                    });
                }
            }
            Event::ScrollDelta(s) => self.send(&Msg::Scroll {
                dx: s.dx.into(),
                dy: s.dy.into(),
                f: 4,
            }),
            Event::ScrollDiscrete(s) => self.send(&Msg::Scroll {
                dx: f64::from(s.discrete_dx) / 12.,
                dy: f64::from(s.discrete_dy) / 12.,
                f: 2,
            }),
            Event::ScrollStop(_) | Event::ScrollCancel(_) => self.send(&Msg::Scroll {
                dx: 0.,
                dy: 0.,
                f: 5,
            }),
            _ => (),
        }
        false
    }
}

// x/y are normalized to the peer display. Pressure is measured on the local
// display, so a brief touch at the edge never sends a click to the other PC.
#[derive(Clone, Copy)]
struct Boundary {
    side: Side,
    line: i32,
    start: i32,
    length: i32,
    width: f64,
    height: f64,
}

impl Boundary {
    fn segment(self, protect: bool) -> (i32, i32, i32, i32) {
        // Leave the compositor in charge of hot corners, even for clicks
        // during the pressure timeout. Keep the original coordinate scale.
        let margin = if protect { 48.min(self.length / 4) } else { 0 };
        let start = self.start + margin;
        let end = self.start + self.length - 1 - margin;
        match self.side {
            Side::Left | Side::Right => (self.line, start, self.line, end),
            Side::Top | Side::Bottom => (start, self.line, end, self.line),
        }
    }
    fn position(self, p: (f32, f32)) -> (f64, f64) {
        let fraction = |n: f32| {
            ((f64::from(n) - f64::from(self.start)) / f64::from(self.length)).clamp(0., 1.)
        };
        match self.side {
            Side::Left => (1., fraction(p.1)),
            Side::Right => (0., fraction(p.1)),
            Side::Top => (fraction(p.0), 1.),
            Side::Bottom => (fraction(p.0), 0.),
        }
    }
    fn local(self, (x, y): (f64, f64)) -> (f64, f64) {
        let l = f64::from(self.line);
        let along = |n: f64| {
            f64::from(self.start)
                + (n * f64::from(self.length)).clamp(0., f64::from(self.length - 1))
        };
        match self.side {
            Side::Left => (l + 3., along(y)),
            Side::Right => (l - 3., along(y)),
            Side::Top => (along(x), l + 3.),
            Side::Bottom => (along(x), l - 3.),
        }
    }
    fn outward(self, x: f64, y: f64) -> f64 {
        match self.side {
            Side::Left => -x,
            Side::Right => x,
            Side::Top => -y,
            Side::Bottom => y,
        }
    }
}

struct Crossing {
    id: Option<u32>,
    border: Boundary,
    point: (f64, f64),
    pressure: f64,
    active: bool,
}

impl Crossing {
    fn motion(&mut self, dx: f64, dy: f64) -> bool {
        let b = self.border;
        if !self.active {
            self.pressure += b.outward(dx, dy);
            if self.pressure < 0. {
                return true;
            }
            if self.pressure < 24. {
                return false;
            }
            self.active = true;
        }
        let x = self.point.0 + dx / b.width;
        let y = self.point.1 + dy / b.height;
        self.point = (x.clamp(0., 1.), y.clamp(0., 1.));
        match b.side {
            Side::Left => x >= 1.,
            Side::Right => x <= 0.,
            Side::Top => y >= 1.,
            Side::Bottom => y <= 0.,
        }
    }
    fn handle(&mut self, client: &mut Client, event: Event, target: Target) -> bool {
        match event {
            Event::PointerMotion(m) => {
                let done = self.motion(m.dx.into(), m.dy.into());
                if !done && self.active {
                    if !client.on_peer {
                        client.enter_peer();
                    }
                    self.send(client, target);
                }
                done
            }
            Event::DeviceStopEmulating(_) | Event::DeviceRemoved(_) => true,
            Event::KeyboardKey(_)
            | Event::Button(_)
            | Event::ScrollDiscrete(_)
            | Event::ScrollDelta(_)
                if !self.active =>
            {
                true
            }
            _ if self.active => client.peer_input(event),
            _ => false,
        }
    }

    fn send(&self, client: &Client, target: Target) {
        let pixel = |v: f64, n: u32| (v * f64::from(n)).clamp(0., f64::from(n - 1));
        let (x, y) = (
            pixel(self.point.0, target.width),
            pixel(self.point.1, target.height),
        );
        let msg = if target.mirror {
            Msg::Motion { x, y }
        } else {
            Msg::PrimaryMotion { x, y }
        };
        client.send(&msg);
    }
}

async fn capture(weak: &Owner, target: Target, side: Side, protect: bool) -> anyhow::Result<()> {
    // A private D-Bus connection binds the session to this one client and
    // closes it even if the link disappears during the permission dialog.
    let portal = InputCapture::with_connection(ashpd::zbus::Connection::session().await?).await?;
    let caps = Capabilities::KEYBOARD | Capabilities::POINTER;
    let (session, allowed) = if portal.version() >= 2 {
        let session = portal.create_session2(Default::default()).await?;
        let grant = portal
            .start(
                &session,
                None,
                StartOptions::default().set_capabilities(caps),
            )
            .await?
            .response()?;
        (session, grant.capabilities())
    } else {
        portal
            .create_session(None, CreateSessionOptions::default().set_capabilities(caps))
            .await?
    };
    ensure!(allowed.contains(caps), "input sharing permission denied");
    let mut disabled = portal.receive_disabled().await?.fuse();
    let mut stopped = portal.receive_deactivated().await?.fuse();
    let mut activated = portal.receive_activated().await?.fuse();
    let mut changed = portal.receive_zones_changed().await?.fuse();
    let mut closed = session.receive_closed().await?.fuse();
    let zones = portal
        .zones(&session, Default::default())
        .await?
        .response()?;
    let zone = zones
        .regions()
        .iter()
        .max_by_key(|r| match side {
            Side::Left => -i64::from(r.x_offset()),
            Side::Right => i64::from(r.x_offset()) + i64::from(r.width()),
            Side::Top => -i64::from(r.y_offset()),
            Side::Bottom => i64::from(r.y_offset()) + i64::from(r.height()),
        })
        .context("no desktop zone")?;
    let (x, y, w, h) = (
        zone.x_offset(),
        zone.y_offset(),
        i32::try_from(zone.width())?,
        i32::try_from(zone.height())?,
    );
    ensure!(w > 6 && h > 6, "invalid desktop zone");
    let (line, start, length) = match side {
        Side::Left => (x, y, h),
        Side::Right => (x + w, y, h),
        Side::Top => (y, x, w),
        Side::Bottom => (y + h, x, w),
    };
    let border = Boundary {
        side,
        line,
        start,
        length,
        width: f64::from(w),
        height: f64::from(h),
    };
    let fd = portal.connect_to_eis(&session, Default::default()).await?;
    let ctx = ei::Context::new(UnixStream::from(fd))?;
    let (_connection, events) = ctx
        .handshake_async_io("tonari", ei::handshake::ContextType::Receiver)
        .await?;
    let mut events = events.fuse();
    let barrier = Barrier::new(BarrierID::new(1).unwrap(), border.segment(protect));
    let result = portal
        .set_pointer_barriers(&session, &[barrier], zones.zone_set(), Default::default())
        .await?
        .response()?;
    ensure!(result.failed_barriers().is_empty(), "screen edge rejected");
    portal.enable(&session, Default::default()).await?;
    weak.upgrade()
        .context("window closed")?
        .borrow_mut()
        .edge_ready = true;
    log::info!("screen edge enabled ({})", side.name());
    let mut crossing: Option<Crossing> = None;
    let mut deadline = futures_util::future::Fuse::terminated();
    loop {
        let release = select_biased! {
            _ = closed.next() => break,
            _ = disabled.next() => break,
            _ = changed.next() => break,
            signal = stopped.next() => {
                let Some(signal) = signal else { break };
                if crossing.as_ref().is_some_and(|s| s.id == signal.activation_id()) {
                    crossing = None;
                    weak.upgrade().context("window closed")?.borrow_mut().leave_peer();
                }
                continue;
            },
            signal = activated.next() => {
                let Some(signal) = signal else { break };
                ensure!(crossing.is_none(), "overlapping activations");
                ensure!(
                    matches!(signal.barrier_id(), Some(ActivatedBarrier::Barrier(id)) if id.get() == 1),
                    "unexpected activation outside the selected screen edge"
                );
                let cursor = signal.cursor_position().context("missing cursor position")?;
                crossing = Some(Crossing {
                    id: signal.activation_id(),
                    border,
                    point: border.position(cursor),
                    pressure: 0.,
                    active: false,
                });
                deadline = glib::timeout_future(Duration::from_millis(350)).fuse();
                continue;
            },
            _ = deadline => crossing.as_ref().is_some_and(|s| !s.active),
            event = events.next() => {
                let Some(event) = event else { break };
                let event = event?;
                if let Event::SeatAdded(seat) = event {
                    seat.seat.bind_capabilities(Cap::Pointer | Cap::Keyboard | Cap::Scroll | Cap::Button);
                    ctx.flush()?;
                    continue;
                }
                if matches!(event, Event::Disconnected(_) | Event::SeatRemoved(_)) {
                    break;
                }
                let Some(state) = crossing.as_mut() else { continue };
                let owner = weak.upgrade().context("window closed")?;
                state.handle(&mut owner.borrow_mut(), event, target)
            },
        };
        if release && let Some(s) = crossing.take() {
            weak.upgrade()
                .context("window closed")?
                .borrow_mut()
                .leave_peer();
            let opts = ReleaseOptions::default()
                .set_activation_id(s.id)
                .set_cursor_position(s.border.local(s.point));
            portal.release(&session, opts).await?;
        }
    }
    let _ = session.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn start(side: Side) -> Crossing {
        let border = Boundary {
            side,
            line: 0,
            start: 0,
            length: 800,
            width: 1280.,
            height: 800.,
        };
        Crossing {
            id: Some(1),
            border,
            point: border.position((400., 400.)),
            pressure: 0.,
            active: false,
        }
    }
    #[test]
    fn fullscreen_mirror_keeps_the_pointer_in_its_window() {
        let target = |mirror| Target {
            side: None,
            width: 1920,
            height: 1080,
            mirror,
        };
        assert!(!switchable(target(true), true));
        assert!(switchable(target(true), false));
        assert!(switchable(target(false), true));
    }

    #[test]
    fn leaving_a_screen_and_returning_preserves_height() {
        let mut s = start(Side::Left);
        assert_eq!(s.border.segment(false), (0, 0, 0, 799));
        assert_eq!(s.point, (1., 0.5));
        assert!(!s.motion(-6., 0.));
        assert!(!s.active);
        assert!(!s.motion(-32., 40.));
        assert!(s.active);
        assert!(s.point.0 > 0.9 && s.point.0 < 1.);
        assert!(s.motion(55., 0.));
        let (x, y) = s.border.local(s.point);
        assert_eq!(x, 3.);
        assert!((y - 440.).abs() < 1e-6);
    }
    #[test]
    fn protected_edges_keep_corners_local_and_preserve_scale() {
        for side in [Side::Left, Side::Right, Side::Top, Side::Bottom] {
            let mut b = start(side).border;
            b.line = -100;
            b.start = -400;
            let vertical = matches!(side, Side::Left | Side::Right);
            let segment = |a, z| {
                if vertical {
                    (-100, a, -100, z)
                } else {
                    (a, -100, z, -100)
                }
            };
            assert_eq!(b.segment(false), segment(-400, 399));
            assert_eq!(b.segment(true), segment(-352, 351));
            let p = b.position((-352., -352.));
            assert_eq!(if vertical { p.1 } else { p.0 }, 48. / 800.);
            b.length = 64;
            assert_eq!(b.segment(true), segment(-384, -353));
        }
    }

    #[test]
    fn all_edges_require_outward_motion_and_return_on_the_near_side() {
        for (side, x, y) in [
            (Side::Left, -1., 0.),
            (Side::Right, 1., 0.),
            (Side::Top, 0., -1.),
            (Side::Bottom, 0., 1.),
        ] {
            let mut s = start(side);
            assert!(s.motion(-x, -y));
            assert!(!s.active);
            let mut s = start(side);
            assert!(!s.motion(30. * x, 30. * y));
            assert!(s.active);
            assert!(!s.motion(3000. * x, 3000. * y));
            assert!(s.motion(-3000. * x, -3000. * y));
        }
    }
}
