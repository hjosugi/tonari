//! One linked client per selected monitor. Only the main window owns desktop
//! barriers and preferences. Each window has its own input focus and stream.
use super::{Client, ConnectOptions, Shared};
use crate::{
    link,
    proto::{self, Screen},
};
use anyhow::ensure;
use gtk4::{gdk, prelude::*};
use std::rc::Rc;

#[derive(Clone, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Mirror {
    pub source: String,
    pub local: Option<u32>,
}

#[derive(Clone, Default, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Selection(pub(super) Vec<Mirror>);

pub fn selector(name: &str) -> anyhow::Result<String> {
    ensure!(
        proto::valid_connector(name)
            && (!name.bytes().all(|b| b.is_ascii_digit())
                || name.parse::<u32>().is_ok_and(|i| (1..=64).contains(&i))),
        "use a connector or a one-based number from tonari displays"
    );
    Ok(name.to_string())
}

impl Selection {
    pub fn parse(text: Option<&str>) -> anyhow::Result<Self> {
        let Some(text) = text.filter(|s| !s.is_empty()) else {
            return Ok(Self::default());
        };
        let mut views = Vec::new();
        for item in text.split(',') {
            let (source, local) = match item.trim().split_once('@') {
                Some((s, index)) => (s, Some(index.parse::<u32>()?)),
                None => (item.trim(), None),
            };
            ensure!(views.len() < 64, "too many monitors");
            views.push(Mirror {
                source: selector(source)?,
                local,
            });
        }
        let selection = Self(views);
        selection.check()?;
        Ok(selection)
    }

    pub(super) fn check(&self) -> anyhow::Result<()> {
        for (i, view) in self.0.iter().enumerate() {
            selector(&view.source)?;
            ensure!(
                !self.0[..i].iter().any(|v| view.source == v.source),
                "the same monitor was selected twice"
            );
            ensure!(
                !self.0[..i]
                    .iter()
                    .any(|v| view.local.is_some() && view.local == v.local),
                "duplicate local monitor"
            );
        }
        Ok(())
    }

    pub(super) fn config(&self) -> String {
        self.0
            .iter()
            .map(|v| match v.local {
                Some(index) => format!("{}@{index}", v.source),
                None => v.source.clone(),
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Pin all numeric choices to the *same* welcome, before opening any
    /// other connections. Never select a replacement by index on reconnect.
    pub(super) fn pin(&mut self, screens: &[Screen]) -> anyhow::Result<()> {
        for v in &mut self.0 {
            if v.source.bytes().all(|c| c.is_ascii_digit()) {
                v.source = link::resolve(screens, &v.source)
                    .ok_or_else(|| anyhow::anyhow!("monitor {} is not shared", v.source))?;
            }
        }
        self.check()
    }
}

impl ConnectOptions {
    // Keep an unplugged anchor in the preferences, but do not require it
    // for an automatically placed extension or automatic edge detection.
    pub(super) fn active_anchor(&self) -> Option<&str> {
        self.relative_to.as_deref().filter(|_| {
            !self.mirror && (self.position.is_some() || (self.edge && self.side.is_some()))
        })
    }

    pub(super) fn source(&self) -> Option<String> {
        if self.mirror {
            self.selection.0.first().map(|v| v.source.clone())
        } else {
            self.active_anchor().map(str::to_owned)
        }
    }

    pub(super) fn local_index(&self) -> u32 {
        self.selection
            .0
            .first()
            .filter(|_| self.mirror)
            .and_then(|v| v.local)
            .unwrap_or(self.monitor)
    }

    fn extras(&self) -> &[Mirror] {
        &self.selection.0[usize::from(self.mirror && !self.selection.0.is_empty())..]
    }
}

impl Client {
    pub(super) fn update_screens(&mut self, screens: Vec<Screen>) {
        self.screens = screens;
        if let Some(anchor) = &self.opts.relative_to
            && let Some(id) = link::resolve(&self.screens, anchor)
        {
            self.opts.relative_to = Some(id);
        }
        if let Err(e) = self.opts.selection.pin(&self.screens) {
            log::warn!("{e}");
        }
        if self.opts.mirror
            && let Some(name) = self.opts.source()
        {
            self.window
                .set_title(Some(&format!("tonari: {} · {name}", self.opts.host)));
        } else {
            self.window
                .set_title(Some(&format!("tonari: {}", self.opts.host)));
        }
    }

    pub(super) fn close_extras(this: &Shared) {
        let children = std::mem::take(&mut this.borrow_mut().children);
        for child in children {
            Self::close_extra(&child);
        }
    }

    /// Close a window that no longer belongs to the list. It must not stay to
    /// ask about its transfers: nothing would be left to serve it.
    fn close_extra(child: &Shared) {
        let window = {
            let mut c = child.borrow_mut();
            c.files.leave = true;
            c.window.clone()
        };
        window.close();
    }

    pub(super) fn sync_extras(this: &Shared) {
        let c = this.borrow();
        if c.parent.is_some() || c.receiver.is_none() || c.quitting {
            return;
        }
        let Some(app) = c.window.application() else {
            return;
        };
        let mut base = c.opts.clone();
        if base.selection.pin(&c.screens).is_err() {
            drop(c);
            Self::close_extras(this);
            this.borrow()
                .notice("指定した画面を確認できません。接続先の画面一覧を確認してください");
            return;
        }
        let ip = c.host_ip;
        let id = c.client_id.clone();
        let count = gdk::Display::default().map_or(0, |d| d.monitors().n_items());
        drop(c);
        this.borrow_mut().opts.selection = base.selection.clone();
        let mut children = std::mem::take(&mut this.borrow_mut().children);
        // Reserve every surviving stream by its pinned connector before
        // reusing spare windows. Inserting a view must not displace the rest.
        let mut keep: Vec<_> = base
            .extras()
            .iter()
            .map(|view| {
                let i = children.iter().position(|child| {
                    child
                        .borrow()
                        .opts
                        .selection
                        .0
                        .first()
                        .is_some_and(|old| old.source == view.source)
                })?;
                Some(children.swap_remove(i))
            })
            .collect();
        let mut next: Vec<Shared> = Vec::with_capacity(keep.len());
        let mut used = Vec::new();
        if !base.windowed {
            used.push(base.local_index());
        }
        for (index, view) in base.extras().iter().enumerate() {
            let mut options = base.clone();
            options.mirror = true;
            options.edge = false;
            options.relative_to = None;
            options.selection = Selection(vec![Mirror {
                source: view.source.clone(),
                local: None,
            }]);
            options.monitor = view.local.unwrap_or(0);
            options.windowed = base.windowed
                || view.local.is_none()
                || options.monitor >= count
                || used.contains(&options.monitor);
            if !options.windowed {
                used.push(options.monitor);
            }
            let child = if let Some(child) = keep[index].take().or_else(|| children.pop()) {
                super::settings::apply_options(&child, options);
                child
            } else {
                // A slot belongs to a window, never to a remote connector.
                // Both assigned windows and pending matches still own theirs.
                let slot = (0..=keep.len())
                    .map(|n| format!("{id}-m{n}"))
                    .find(|id| {
                        next.iter()
                            .chain(keep.iter().flatten())
                            .all(|c| c.borrow().client_id != *id)
                    })
                    .expect("there is one more slot than live windows");
                Self::build(&app, options, ip, slot, Some(Rc::downgrade(this)))
            };
            next.push(child);
        }
        this.borrow_mut().children = next;
        for child in children {
            Self::close_extra(&child);
        }
    }

    pub(super) fn owner(this: &Shared) -> Shared {
        this.borrow()
            .parent
            .as_ref()
            .and_then(|w| w.upgrade())
            .unwrap_or_else(|| this.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Rect;
    #[test]
    fn pin_only_one_and_five_across_reordering() {
        let mut screens: Vec<_> = (1..=5)
            .map(|i| Screen {
                connector: format!("DP-{i}"),
                primary: i == 2,
                area: Rect {
                    x: (i - 1) * 800,
                    y: 0,
                    w: 800,
                    h: 600,
                },
                width: 800,
                height: 600,
            })
            .collect();
        let mut selection = Selection::parse(Some("1@0,5@1")).unwrap();
        selection.pin(&screens).unwrap();
        screens.reverse();
        selection.pin(&screens).unwrap();
        assert_eq!(selection.config(), "DP-1@0,DP-5@1");
        assert!(
            Selection::parse(Some("1,DP-5"))
                .unwrap()
                .pin(&screens)
                .is_err()
        );
        for bad in ["0", "1,1", "2@1,3@1", "1,,5", "DP-2\\n", "1@"] {
            assert!(Selection::parse(Some(bad)).is_err());
        }
    }
}
