//! File transactions are scoped to the authenticated display connection.
//! A drop can arrive from another, focused window, but must never set the
//! desktop selection. Clipboard gestures also require the current owner.
use super::{Conn, Server};
use crate::clipboard::{Selection, Waiting};
use crate::files::{Event, Failure, Job, Op, Transfer};
use crate::proto::Msg;
use std::{cell::RefCell, path::PathBuf, rc::Weak};

impl Conn {
    pub(super) fn start_files(
        &mut self,
        weak: Weak<RefCell<Server>>,
        conn: u64,
        id: u64,
        job: Job,
    ) {
        if self.transfer.is_some() {
            self.send(&Msg::Files {
                id,
                op: Op::Failed(Failure::Busy),
            });
            return;
        }
        let staged = matches!(job, Job::Receive { into: Some(_), .. });

        self.transfer = Some(Transfer::start(id, job, move |event| {
            let Some(server) = weak.upgrade() else { return };
            let mut server = server.borrow_mut();
            let Some(c) = server.conns.get_mut(&conn) else {
                return;
            };
            if !c.transfer.as_ref().is_some_and(|t| t.id == id) {
                return;
            }
            match event {
                Event::Wire(op) => c.send(&Msg::Files { id, op }),
                Event::Progress { .. } => (),
                Event::Sent { .. } => c.transfer = None,
                Event::Received(paths) => {
                    c.transfer = None;
                    if staged {
                        c.uploaded = Some((id, paths.clone()));
                    }
                    if staged && c.is_announced(id) {
                        c.deliver(id, &paths);
                    } else if c
                        .clipboard
                        .as_ref()
                        .is_some_and(|host| c.paste_files == Some(host.revision()))
                    {
                        c.publish_files(weak.clone(), conn, id, paths);
                    } else {
                        c.send(&Msg::Files {
                            id,
                            op: Op::Done {
                                folder: crate::files::folder(&paths),
                                selected: false,
                                saved: crate::files::first_name(&paths),
                            },
                        });
                    }
                }
                Event::Failed(reason, _) => {
                    c.transfer = None;
                    c.answer(id, None);
                    c.send(&Msg::Files {
                        id,
                        op: Op::Failed(reason),
                    });
                }
            }
        }));
    }

    /// Tell the viewer what was copied. The files stay here until it asks.
    pub(super) fn list_files(&mut self, id: u64, paths: Vec<PathBuf>, cut: bool) {
        let op = match crate::files::list(&paths, cut) {
            Ok(listed) => {
                if self.offered.len() >= 4 {
                    self.offered.remove(0);
                }
                self.offered.push((id, paths));
                listed
            }
            Err(reason) => Op::Failed(reason),
        };
        self.send(&Msg::Files { id, op });
    }

    fn is_announced(&self, id: u64) -> bool {
        self.announced == Some(id) || self.wanted.iter().any(|(n, _)| *n == id)
    }

    /// Something on the host pastes the announced files: ask for them once.
    pub(super) fn wanted(&mut self, waiting: Waiting) {
        let Some(id) = self.announced.filter(|_| self.wanted.len() < 8) else {
            return;
        };
        let asked = self.wanted.iter().any(|(n, _)| *n == id)
            || self.transfer.as_ref().is_some_and(|t| t.id == id);
        self.wanted.push((id, waiting));
        if !asked {
            self.send(&Msg::Files { id, op: Op::Fetch });
        }
    }

    /// Finish the pastes waiting for this batch, with its files or nothing.
    fn answer(&mut self, id: u64, paths: Option<&[PathBuf]>) {
        let (now, later) = std::mem::take(&mut self.wanted)
            .into_iter()
            .partition::<Vec<_>, _>(|(n, _)| *n == id);
        self.wanted = later;
        for (_, waiting) in now {
            waiting.finish(paths);
        }
    }

    fn deliver(&mut self, id: u64, paths: &[PathBuf]) {
        self.answer(id, Some(paths));
        if self.announced == Some(id)
            && let Some(host) = &self.clipboard
        {
            host.arrived(paths);
        }
        self.send(&Msg::Files {
            id,
            op: Op::Done {
                folder: crate::files::folder(paths),
                selected: true,
                saved: crate::files::first_name(paths),
            },
        });
    }
}

impl Conn {
    /// Put received files on the host's clipboard, then report it.
    fn publish_files(&self, weak: Weak<RefCell<Server>>, conn: u64, id: u64, paths: Vec<PathBuf>) {
        let folder = crate::files::folder(&paths);
        let saved = crate::files::first_name(&paths);
        let Some(host) = &self.clipboard else {
            return;
        };
        host.publish(Selection::Files(paths), move |ok| {
            if let Some(s) = weak.upgrade()
                && let Some(c) = s.borrow_mut().conns.get_mut(&conn)
            {
                let op = Op::Done {
                    folder,
                    selected: ok,
                    saved,
                };
                c.send(&Msg::Files { id, op });
            }
        });
    }
}

impl Server {
    pub(super) fn files(&mut self, conn: u64, id: u64, op: Op) {
        let locked = self.shield_active;
        let Some(c) = self.conns.get_mut(&conn) else {
            return;
        };
        if !self.opts.files || !self.opts.clipboard || !c.sent_ready {
            return;
        }
        match op {
            Op::Copy => {
                if let Some(host) = &c.clipboard
                    && c.transfer.is_none()
                {
                    host.arm(id);
                }
            }
            // Later parts of a list go to the running transfer below.
            Op::Offer {
                entries,
                drop,
                more,
                ..
            } if !c.transfer.as_ref().is_some_and(|t| t.id == id) => {
                // Asked for by a paste here, even if the viewer has since
                // moved on to something else.
                let announced = !drop && c.is_announced(id);
                if c.transfer.is_some() || (!drop && !announced && c.clipboard.is_none()) {
                    if !drop {
                        c.answer(id, None);
                    }
                    c.send(&Msg::Files {
                        id,
                        op: Op::Failed(Failure::Busy),
                    });
                    return;
                }
                c.paste_files = c
                    .clipboard
                    .as_ref()
                    .filter(|_| !drop && !announced)
                    .map(|host| host.revision());
                let into = match drop {
                    true => None,
                    false => match crate::files::new_batch() {
                        Ok(batch) => Some(batch),
                        Err(_) => return,
                    },
                };
                let job = Job::Receive {
                    entries,
                    more,
                    into,
                };
                c.start_files(self.weak.clone(), conn, id, job);
            }
            Op::Announce => {
                let Some(host) = &c.clipboard else {
                    c.send(&Msg::Files {
                        id,
                        op: Op::Failed(Failure::Busy),
                    });
                    return;
                };
                c.announced = Some(id);
                let here = c.uploaded.as_ref().filter(|(batch, paths)| {
                    *batch == id && paths.iter().all(|p| p.symlink_metadata().is_ok())
                });
                let selection = match here {
                    Some((_, paths)) => Selection::Files(paths.clone()),
                    None => Selection::Pending,
                };
                host.publish(selection, |_| {});
            }
            Op::Fetch => {
                let listed = c.offered.iter().find(|(n, _)| *n == id);
                match listed.map(|(_, paths)| paths.clone()) {
                    Some(paths) if !locked => c.start_files(
                        self.weak.clone(),
                        conn,
                        id,
                        Job::Send {
                            paths,
                            drop: false,
                            tree: true,
                        },
                    ),
                    _ => c.send(&Msg::Files {
                        id,
                        op: Op::Failed(Failure::Source),
                    }),
                }
            }
            Op::Reuse => {
                let kept = c.uploaded.as_ref().filter(|(batch, paths)| {
                    *batch == id
                        && paths
                            .iter()
                            .all(|p| p.symlink_metadata().is_ok_and(|m| m.is_file()))
                });
                if c.transfer.is_none()
                    && c.clipboard.is_some()
                    && let Some((_, paths)) = kept
                {
                    let paths = paths.clone();
                    c.publish_files(self.weak.clone(), conn, id, paths);
                } else {
                    c.send(&Msg::Files {
                        id,
                        op: Op::Failed(Failure::Source),
                    });
                }
            }
            Op::Cancel | Op::Failed(_) => {
                c.answer(id, None);
                c.transfer.take_if(|t| t.id == id);
            }
            // The receipt ends what was sent from here. Free the line at once:
            // the next request may be in the same read.
            Op::Done { .. } => {
                c.transfer.take_if(|t| t.id == id);
            }
            _ => {
                let Some(t) = c.transfer.as_ref().filter(|t| t.id == id) else {
                    return;
                };
                if !t.push(op) {
                    c.transfer = None;
                    c.answer(id, None);
                    c.send(&Msg::Files {
                        id,
                        op: Op::Failed(Failure::Interrupted),
                    });
                }
            }
        }
    }
}
