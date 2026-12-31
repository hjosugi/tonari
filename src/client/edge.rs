//! The desktop portal owns the local pointer barrier. Forward events only
//! during an activation for the configured edge of a connected peer.
use super::{
    Client, Msg,
    edge_geometry::{Boundary, Crossing, Route, boundaries},
};
use crate::proto::{Desktop, Rect, Side};
use anyhow::{Context, ensure};
use ashpd::desktop::input_capture::{
    ActivatedBarrier, Barrier, BarrierID, Capabilities, CreateSessionOptions, InputCapture,
    ReleaseOptions, StartOptions,
};
use futures_util::{FutureExt, StreamExt, select_biased};
use gtk4::prelude::{DeviceExt, DisplayExt, GtkWindowExt, SeatExt, WidgetExt};
use gtk4::{gdk, glib};
use reis::{
    ei,
    event::{DeviceCapability as Cap, EiEvent as Event},
};
use std::{cell::RefCell, os::unix::net::UnixStream, rc::Weak, time::Duration};

type Owner = Weak<RefCell<Client>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub desktop: Option<Desktop>,
    pub side: Option<Side>,
    pub width: u32,
    pub height: u32,
    pub mirror: bool,
}

/// A fullscreen mirror already maps this whole screen onto the peer's, so
/// crossing its edge would only throw the pointer to the opposite side. An
/// extended monitor continues onto the peer's own screen there.
fn switchable(target: &Target, fullscreen: bool) -> bool {
    !(target.mirror && fullscreen)
}

#[derive(Clone, PartialEq)]
pub(super) struct Plan {
    target: Target,
    routes: Vec<Route>,
    protect: bool,
}

impl Client {
    pub(super) fn sync_edge(&mut self) {
        let wanted = self
            .layout
            .as_ref()
            .filter(|target| {
                self.opts.edge
                    && !self.opts.view_only
                    && !self.quitting
                    && self.receiver.is_some()
                    && switchable(target, self.window.is_fullscreen())
            })
            .and_then(|target| {
                let routes = target.routes(self.opts.side, self.opts.relative_to.as_deref());
                (!routes.is_empty()).then(|| Plan {
                    target: target.clone(),
                    routes,
                    protect: self.opts.protect_corners,
                })
            });
        if self.edge_running == wanted {
            return;
        }
        self.leave_peer();
        self.edge_ready = false;
        self.edge_running = wanted.clone();
        // Updating the peer layout must not close the authorized session
        // and show another permission dialog. Coalesce rapid rearrangements.
        if let (Some(plan), Some(updates)) = (&wanted, &self.edge_updates)
            && updates.force_send(plan.clone()).is_ok()
        {
            return;
        }
        self.edge_updates = None;
        if let Some(task) = self.edge_task.take() {
            task.abort();
        }
        if let Some(plan) = wanted {
            let (tx, rx) = async_channel::bounded(1);
            self.edge_updates = Some(tx);
            let weak = self.weak.clone();
            self.edge_task = Some(glib::spawn_future_local(async move {
                let result = capture(&weak, plan, rx).await;
                if let Some(client) = weak.upgrade() {
                    let mut c = client.borrow_mut();
                    c.leave_peer();
                    c.edge_ready = false;
                    c.edge_running = None;
                    c.edge_updates = None;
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
        } else if self.window.is_active()
            && let Some(alt) = self.alt.held()
            && let Some(kbd) = self
                .window
                .display()
                .default_seat()
                .and_then(|s| s.keyboard())
            && kbd.modifier_state().contains(gdk::ModifierType::ALT_MASK)
        {
            // A key held across the boundary has no press in the portal's
            // stream. Only restore an Alt observed in this active window.
            self.send_key(alt, true);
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
                self.alt.observe(k.key, pressed);
                let held = |l, r| self.keys.contains(l) || self.keys.contains(r);
                if pressed
                    && ((k.key == 32 && held(29, 97) && held(56, 100) && held(42, 54))
                        || (k.key == 1 && held(125, 126)))
                {
                    return true;
                }
                self.send_key(k.key, pressed);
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

impl Crossing {
    fn handle(
        &mut self,
        client: &mut Client,
        event: Event,
        target: &Target,
        borders: &[Boundary],
    ) -> bool {
        match event {
            Event::PointerMotion(m) => {
                let done = self.motion(m.dx.into(), m.dy.into(), target.desktop.as_ref(), borders);
                if !done && self.active {
                    if !client.on_peer {
                        client.enter_peer();
                    }
                    client.send(&self.message(target));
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
}

async fn install(
    portal: &InputCapture,
    session: &ashpd::desktop::Session<InputCapture>,
    plan: &Plan,
    next_id: &mut u32,
) -> anyhow::Result<(u32, u32, Vec<Boundary>)> {
    let zones = portal
        .zones(session, Default::default())
        .await?
        .response()?;
    let mut regions = Vec::new();
    for r in zones.regions() {
        let area = Rect {
            x: r.x_offset(),
            y: r.y_offset(),
            w: i32::try_from(r.width())?,
            h: i32::try_from(r.height())?,
        };
        ensure!(
            area.valid() && area.w > 6 && area.h > 6,
            "invalid desktop zone"
        );
        regions.push(area);
    }
    let borders = boundaries(&regions, &plan.routes, plan.protect);
    let first = *next_id;
    *next_id = first
        .checked_add(u32::try_from(borders.len())?)
        .context("too many barriers")?;
    let barriers: Vec<_> = borders
        .iter()
        .enumerate()
        .map(|(i, border)| {
            Barrier::new(BarrierID::new(first + i as u32).unwrap(), border.segment())
        })
        .collect();
    let result = portal
        .set_pointer_barriers(session, &barriers, zones.zone_set(), Default::default())
        .await?
        .response()?;
    if !result.failed_barriers().is_empty() {
        log::warn!("{} screen edges rejected", result.failed_barriers().len());
        // Keep every accepted barrier at its original index.
        ensure!(
            result.failed_barriers().len() < borders.len(),
            "all screen edges rejected"
        );
    }
    if !borders.is_empty() {
        portal.enable(session, Default::default()).await?;
    }
    log::info!(
        "screen edge enabled ({} segments)",
        borders.len() - result.failed_barriers().len()
    );
    Ok((zones.zone_set(), first, borders))
}

async fn capture(
    weak: &Owner,
    mut plan: Plan,
    updates: async_channel::Receiver<Plan>,
) -> anyhow::Result<()> {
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
    let fd = portal.connect_to_eis(&session, Default::default()).await?;
    let ctx = ei::Context::new(UnixStream::from(fd))?;
    let (_connection, events) = ctx
        .handshake_async_io("tonari", ei::handshake::ContextType::Receiver)
        .await?;
    let mut events = events.fuse();
    let updates = updates.fuse();
    futures_util::pin_mut!(updates);
    let mut next_id = 1;
    let (mut zone_set, mut first, mut borders) =
        install(&portal, &session, &plan, &mut next_id).await?;
    weak.upgrade()
        .context("window closed")?
        .borrow_mut()
        .edge_ready = !borders.is_empty();
    let mut crossing: Option<Crossing> = None;
    let mut deadline = futures_util::future::Fuse::terminated();
    loop {
        let release = select_biased! {
            _ = closed.next() => break,
            update = updates.next() => {
                let Some(next) = update else { break };
                if let Some(s) = crossing.take() {
                    portal.release(&session, ReleaseOptions::default()
                        .set_activation_id(s.id).set_cursor_position(s.release())).await?;
                }
                // Mutter rejects new barriers on an enabled session. A local
                // ZonesChanged already disables it, a peer layout update does not.
                if !borders.is_empty() {
                    portal.disable(&session, Default::default()).await?;
                }
                plan = next;
                (zone_set, first, borders) = install(&portal, &session, &plan, &mut next_id).await?;
                weak.upgrade().context("window closed")?.borrow_mut().edge_ready = !borders.is_empty();
                continue;
            },
            signal = changed.next() => {
                let Some(signal) = signal else { break };
                if signal.zone_set().is_some_and(|id| id < zone_set) { continue; }
                crossing = None;
                weak.upgrade().context("window closed")?.borrow_mut().leave_peer();
                (zone_set, first, borders) = install(&portal, &session, &plan, &mut next_id).await?;
                weak.upgrade().context("window closed")?.borrow_mut().edge_ready = !borders.is_empty();
                continue;
            },
            _ = disabled.next() => break,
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
                let border = match signal.barrier_id() {
                    Some(ActivatedBarrier::Barrier(id)) => id.get().checked_sub(first)
                        .and_then(|i| borders.get(i as usize)),
                    _ => None,
                };
                let (Some(&border), Some(cursor)) = (border, signal.cursor_position()) else {
                    portal.release(&session, ReleaseOptions::default()
                        .set_activation_id(signal.activation_id())).await?;
                    continue;
                };
                ensure!(crossing.is_none(), "overlapping activations");
                crossing = Some(Crossing::new(signal.activation_id(), border, cursor));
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
                state.handle(&mut owner.borrow_mut(), event, &plan.target, &borders)
            },
        };
        if release && let Some(s) = crossing.take() {
            weak.upgrade()
                .context("window closed")?
                .borrow_mut()
                .leave_peer();
            let opts = ReleaseOptions::default()
                .set_activation_id(s.id)
                .set_cursor_position(s.release());
            portal.release(&session, opts).await?;
        }
    }
    let _ = session.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fullscreen_mirror_keeps_the_pointer_in_its_window() {
        let target = |mirror| Target {
            desktop: None,
            side: None,
            width: 1920,
            height: 1080,
            mirror,
        };
        assert!(!switchable(&target(true), true));
        assert!(switchable(&target(true), false));
        assert!(switchable(&target(false), true));
    }
}
