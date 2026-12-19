//! One logind inhibitor per ready connection. Keeping the descriptor open
//! blocks sleep without inhibiting GNOME's idle detection or screen lock.
use std::os::fd::OwnedFd;

use anyhow::{Context, Result};
use gtk4::{gio, glib, prelude::*};

pub enum Inhibitor {
    Pending(glib::JoinHandle<()>),
    Held(OwnedFd),
}

impl Inhibitor {
    pub fn request(done: impl FnOnce(Result<Self>) + 'static) -> Self {
        Self::Pending(glib::spawn_future_local(async move {
            done(acquire().await.map(Self::Held));
        }))
    }

    /// Only report a release if logind actually granted the lock.
    pub fn release(self) -> bool {
        match self {
            Self::Pending(task) => {
                task.abort();
                false
            }
            Self::Held(fd) => {
                drop(fd);
                true
            }
        }
    }
}

async fn acquire() -> Result<OwnedFd> {
    let bus = gio::bus_get_future(gio::BusType::System).await?;
    let (reply, fds) = bus
        .call_with_unix_fd_list_future(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "Inhibit",
            Some(&("sleep", "tonari", "Remote desktop connected", "block").to_variant()),
            Some(glib::VariantTy::new("(h)")?),
            gio::DBusCallFlags::NONE,
            3000,
            None::<&gio::UnixFDList>,
        )
        .await?;
    let (index,) = reply
        .get::<(glib::variant::Handle,)>()
        .context("missing inhibitor handle")?;
    let fds = fds.context("missing inhibitor descriptor")?;
    anyhow::ensure!(
        (0..fds.length()).contains(&index.0),
        "invalid inhibitor handle"
    );
    Ok(fds.get(index.0)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    #[test]
    fn independent_clients_release_only_their_own_lock() {
        let (a, mut reader) = UnixStream::pair().unwrap();
        let b = a.try_clone().unwrap();
        let first = Inhibitor::Held(a.into());
        let second = Inhibitor::Held(b.into());
        reader.set_nonblocking(true).unwrap();
        assert!(first.release());
        assert_eq!(
            reader.read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(second.release());
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn disconnect_before_reply_cancels_request() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let pending = Inhibitor::request(|_| panic!("already disconnected"));
            assert!(!pending.release());
            while ctx.iteration(false) {}
        })
        .unwrap();
    }

    #[test]
    #[ignore = "takes a temporary host sleep inhibitor on a running logind"]
    fn logind_sleep_lock() {
        let ctx = glib::MainContext::new();
        ctx.block_on(async {
            let lock = Inhibitor::Held(acquire().await.unwrap());
            let list = std::process::Command::new("systemd-inhibit")
                .args(["--list", "--no-pager"])
                .output()
                .unwrap();
            assert!(list.status.success());
            assert!(String::from_utf8_lossy(&list.stdout).lines().any(
                |line| line.contains("tonari")
                    && line.contains("Remote desktop connected")
                    && line.contains("sleep")
                    && line.contains("block")
            ));
            assert!(lock.release());
        });
    }
}
