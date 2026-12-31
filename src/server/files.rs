//! File transactions are scoped to the authenticated display connection.
//! A drop can arrive from another, focused window, but must never set the
//! desktop selection. Clipboard gestures also require the current owner.
use super::{Conn, Server};
use crate::clipboard::Selection;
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
                    if c.clipboard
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
                Event::Failed(reason) => {
                    c.transfer = None;
                    c.send(&Msg::Files {
                        id,
                        op: Op::Failed(reason),
                    });
                }
            }
        }));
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
            Op::Offer { entries, drop } => {
                if c.transfer.is_some() || (!drop && c.clipboard.is_none()) {
                    c.send(&Msg::Files {
                        id,
                        op: Op::Failed(Failure::Busy),
                    });
                    return;
                }
                c.paste_files = c
                    .clipboard
                    .as_ref()
                    .filter(|_| !drop)
                    .map(|host| host.revision());
                let into = match drop {
                    true => None,
                    false => match crate::files::new_batch() {
                        Ok(batch) => Some(batch),
                        Err(_) => return,
                    },
                };
                c.start_files(self.weak.clone(), conn, id, Job::Receive { entries, into });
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
            _ => {
                let Some(t) = c.transfer.as_ref().filter(|t| t.id == id) else {
                    return;
                };
                if matches!(op, Op::Cancel | Op::Failed(_)) {
                    c.transfer = None;
                } else if !t.push(op) {
                    c.transfer = None;
                    c.send(&Msg::Files {
                        id,
                        op: Op::Failed(Failure::Interrupted),
                    });
                }
            }
        }
    }
}
