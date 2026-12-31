//! `tonari doctor` checks what each role needs; `tonari setup` installs the
//! user service and the desktop entry.

use std::path::PathBuf;

use gstreamer as gst;
use gtk4::{gio, glib};

use crate::media::{self, Codec};

struct Check {
    ok: bool,
    what: String,
    hint: &'static str,
}

fn element(name: &str, hint: &'static str) -> Check {
    Check {
        ok: gst::ElementFactory::find(name).is_some(),
        what: format!("GStreamer element {name}"),
        hint,
    }
}

const HINT_PIPEWIRE: &str = "Arch: gst-plugin-pipewire / Debian, Ubuntu: gstreamer1.0-pipewire / Fedora: pipewire-gstreamer";
const HINT_VA: &str = "Arch: gst-plugin-va / Debian, Ubuntu: gstreamer1.0-plugins-bad / Fedora: gstreamer1-plugins-bad-free; and a VA-API driver (mesa for AMD/Intel)";
const HINT_GOOD: &str = "Arch: gst-plugins-good / Debian, Ubuntu: gstreamer1.0-plugins-good / Fedora: gstreamer1-plugins-good";
const HINT_BAD: &str = "Arch: gst-plugins-bad-libs / Debian, Ubuntu: gstreamer1.0-plugins-bad / Fedora: gstreamer1-plugins-bad-free";
const HINT_GTK4: &str = "Arch: gst-plugin-gtk4 / Debian, Ubuntu: gstreamer1.0-gtk4 / Fedora: gstreamer1-plugins-rs (gtk4)";

fn mutter_version(bus: &gio::DBusConnection, name: &str, path: &str) -> Option<i32> {
    bus.call_sync(
        Some(name),
        path,
        "org.freedesktop.DBus.Properties",
        "Get",
        Some(&(name, "Version").into()),
        Some(glib::VariantTy::new("(v)").unwrap()),
        gio::DBusCallFlags::NONE,
        2000,
        gio::Cancellable::NONE,
    )
    .ok()?
    .child_value(0)
    .as_variant()?
    .get::<i32>()
}

pub fn run(codec: Codec) -> anyhow::Result<bool> {
    gst::init()?;
    let c = codec;
    let mut server = vec![
        element("pipewiresrc", HINT_PIPEWIRE),
        element("vapostproc", HINT_VA),
        element(c.encoder, HINT_VA),
        element(c.parser, HINT_BAD),
        element(c.payloader, HINT_GOOD),
        element("fakesink", HINT_GOOD),
    ];
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok();
    let sc = bus.as_ref().and_then(|b| {
        mutter_version(
            b,
            "org.gnome.Mutter.ScreenCast",
            "/org/gnome/Mutter/ScreenCast",
        )
    });
    let rd = bus.as_ref().and_then(|b| {
        mutter_version(
            b,
            "org.gnome.Mutter.RemoteDesktop",
            "/org/gnome/Mutter/RemoteDesktop",
        )
    });
    server.push(Check {
        ok: sc.is_some_and(|v| v >= 3) && rd.is_some(),
        what: format!(
            "mutter screen cast API v{} and remote desktop API v{}",
            sc.map_or("-".into(), |v| v.to_string()),
            rd.map_or("-".into(), |v| v.to_string())
        ),
        hint: "run inside a GNOME (mutter) Wayland session, GNOME 50 or newer",
    });

    let decoder_ok = gst::ElementFactory::find(c.decoder).is_some();
    let mut client = vec![
        element("udpsrc", HINT_GOOD),
        element(c.depayloader, HINT_GOOD),
        element(c.parser, HINT_BAD),
        Check {
            ok: decoder_ok || gst::ElementFactory::find(c.sw_decoder).is_some(),
            what: format!(
                "decoder {} {}",
                c.decoder,
                if decoder_ok {
                    "(GPU)"
                } else {
                    "missing, CPU fallback"
                }
            ),
            hint: HINT_VA,
        },
        element("gtk4paintablesink", HINT_GTK4),
    ];
    client.push(Check {
        ok: gtk4::major_version() == 4 && gtk4::minor_version() >= 14,
        what: format!("GTK {}.{}", gtk4::major_version(), gtk4::minor_version()),
        hint: "GTK 4.14 or newer",
    });

    let print = |title: &str, checks: &[Check]| -> bool {
        println!("{title}");
        let mut all = true;
        for ch in checks {
            println!("  [{}] {}", if ch.ok { " ok " } else { "MISS" }, ch.what);
            if !ch.ok {
                println!("         {}", ch.hint);
                all = false;
            }
        }
        all
    };
    // A 1080p keyframe arrives as a burst of a few hundred kilobytes; a small
    // receive buffer drops part of it and the picture waits for the next one.
    let rmem = std::fs::read_to_string("/proc/sys/net/core/rmem_max")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    client.push(Check {
        ok: rmem.is_some_and(|v| v >= 2 * 1024 * 1024),
        what: format!("UDP receive buffer limit net.core.rmem_max = {}", rmem.map_or("?".into(), |v| v.to_string())),
        hint: "raise it: echo 'net.core.rmem_max = 8388608' | sudo tee /etc/sysctl.d/90-tonari.conf && sudo sysctl --system",
    });
    let s = print("serve (this machine gains a monitor):", &server);
    let cl = print("connect (this machine lends its screen):", &client);
    if let Ok(out) = std::process::Command::new("tailscale")
        .args(["ip", "-4"])
        .output()
        && out.status.success()
    {
        println!(
            "tailscale address: {}",
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    println!(
        "post-quantum key exchange (P-256 + ML-KEM-768): {}",
        if crate::crypto::hybrid_available() {
            "offered when the peer also has OpenSSL 3.5 or newer"
        } else if crate::fips::enabled() {
            "not offered in FIPS mode"
        } else {
            "unavailable, this OpenSSL is older than 3.5 (connections use P-256)"
        }
    );
    let config = crate::config::Config::load()?;
    let on = |key| config.get_parsed("server", key).map(|v| v == Some(true));
    println!(
        "clipboard when this PC connects: {}",
        if config.get_parsed("client", "clipboard")? == Some(true) {
            "shared"
        } else {
            "not shared (turn it on in the viewer's settings)"
        }
    );
    println!(
        "files to and from viewers of this PC: {}",
        if on("clipboard")? && on("files")? {
            "on".into()
        } else {
            format!(
                "off (set clipboard = true and files = true under [server] in {})",
                crate::config::Config::path().display()
            )
        }
    );
    println!(
        "codec checked: {} (use --codec h265 to check HEVC)",
        media::codec(c.name).map_or("?", |c| c.name)
    );
    Ok(s || cl)
}

fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share")
        })
}

fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        })
}

pub fn service_unit(exe: &str) -> String {
    format!(
        "[Unit]\n\
         Description=tonari server: lend this GNOME session virtual monitors\n\
         Documentation=https://github.com/hjosugi/tonari\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target pipewire.service\n\
         \n\
         [Service]\n\
         ExecStart={exe} serve\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n"
    )
}

pub fn desktop_entry(exe: &str) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=tonari\n\
         Comment=Lend this screen, keyboard and mouse to the machine next to you\n\
         Exec={exe} connect\n\
         Icon=video-display\n\
         Terminal=false\n\
         Categories=Utility;Network;\n\
         StartupNotify=true\n"
    )
}

pub fn setup(role: &str) -> anyhow::Result<()> {
    println!("tonari identity (SHA-256): {}", crate::crypto::identity()?);
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    match role {
        "server" => {
            let dir = config_home().join("systemd/user");
            std::fs::create_dir_all(&dir)?;
            let path = dir.join("tonari.service");
            std::fs::write(&path, service_unit(&exe))?;
            println!("wrote {}", path.display());
            for args in [
                &["--user", "daemon-reload"][..],
                &["--user", "enable", "tonari.service"][..],
                &["--user", "restart", "tonari.service"][..],
            ] {
                let status = std::process::Command::new("systemctl")
                    .args(args)
                    .status()?;
                if !status.success() {
                    anyhow::bail!("systemctl {} failed", args.join(" "));
                }
            }
            println!("tonari.service is enabled and running; logs: journalctl --user -u tonari -f");
        }
        "client" => {
            let dir = data_home().join("applications");
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(format!("{}.desktop", crate::APP_ID));
            std::fs::write(&path, desktop_entry(&exe))?;
            println!("wrote {}", path.display());
            println!(
                "set the default host in {} ([client] host = ...)",
                crate::config::Config::path().display()
            );
        }
        other => anyhow::bail!("unknown role {other}: use server or client"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_and_desktop() {
        let u = service_unit("/usr/bin/tonari");
        assert!(u.contains("ExecStart=/usr/bin/tonari serve"));
        assert!(u.contains("WantedBy=graphical-session.target"));
        let d = desktop_entry("/usr/bin/tonari");
        assert!(d.contains("Exec=/usr/bin/tonari connect"));
    }
}
