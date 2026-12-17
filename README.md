# tonari

[日本語](README.ja.md)

tonari lends the screen, keyboard and mouse of one Linux PC to a GNOME machine
next to it. The GNOME machine sees an extra monitor, as if a wireless display
had been plugged in, and the lending PC's keyboard and mouse drive it. It is
not a remote desktop: no second desktop is mirrored, the monitor is a real one
from the compositor's point of view, and windows move onto it like onto any
other screen.

```
 GNOME machine (server)                          the PC next to it (client)
 ┌──────────────────────────────┐               ┌──────────────────────────────┐
 │ mutter: virtual monitor      │  H.264 / RTP  │ fullscreen window, VA-API    │
 │   → PipeWire → VA-API encode │ ────────────► │ decode, DMA-BUF to the       │
 │                              │     UDP       │ compositor                   │
 │ mutter remote desktop API    │ ◄──────────── │ keyboard, clicks, scrolling, │
 │   ← keys, buttons, pointer   │  TCP (JSON)   │ pointer position             │
 └──────────────────────────────┘               └──────────────────────────────┘
```

## What makes it feel local

- **The monitor is created on demand.** When a client connects, mutter adds a
  virtual monitor of exactly the client's resolution and refresh rate; when it
  leaves, the monitor goes away. A dropped connection keeps the monitor for a
  grace period (20 s) so a Wi-Fi hiccup does not shuffle your windows.
- **The pointer never lags.** The client shows its own cursor, drawn by its own
  compositor; only the position is sent. The pointer maps 1:1 onto the remote
  monitor.
- **All keys go across**, including Super, Alt+Tab and other system shortcuts,
  as physical key codes, so the server's keyboard layout and input method
  apply.
- **Short pipeline.** GPU capture (DMA-BUF) → VA-API encode with no B-frames,
  one reference frame and a small buffer → RTP over UDP → VA-API decode →
  DMA-BUF straight into GTK and the compositor. No jitter buffer; a lost packet
  triggers a keyframe request instead of waiting.

## Measured latency

From an application drawing a frame on the remote monitor to that frame being
decoded on the client, measured with `scripts/e2e.sh` (the test app paints the
clock into each frame and the probe reads it back), both ends on one ThinkPad
X13 Gen 1 (Ryzen 5 PRO 4650U, Radeon Vega, mutter 51.1, GStreamer 1.28.9),
H.264 at 20 Mbit/s:

| resolution | median | 95th percentile |
|---|---|---|
| 1280×720 @ 60 | 25 ms | 26 ms |
| 1920×1080 @ 60 | 36 ms | 38 ms |

About 16 ms of this is the remote compositor's own frame (app draws → mutter
composites → capture). Encoding takes about 6 ms at 720p. Over a real network
add the one-way network delay, and on the client up to one display refresh.
On Wi-Fi the network dominates: a busy 5 GHz link easily adds 3–30 ms with
spikes. A cable (even USB Ethernet adapters) is the single biggest improvement.

## Requirements

| | server (gains a monitor) | client (lends its screen) |
|---|---|---|
| desktop | GNOME on Wayland (mutter). Tested with 51; needs the fixed-mode virtual monitors of recent mutter (GNOME 50 or newer) | any Linux desktop, Wayland or X11 |
| libraries | GStreamer 1.24+ with the PipeWire and VA plugins, good and bad plugin sets | GTK 4.14+, GStreamer 1.24+ with the gtk4 sink, good and bad sets, VA plugin |
| GPU | VA-API H.264 (or HEVC) encoder: AMD (Mesa), Intel | VA-API decoder; falls back to the CPU via gst-libav |
| network | reachable from the client. Tailscale is allowed by default | |

`tonari doctor` checks all of this and names the package to install.

## Install, update, uninstall

tonari supports **Linux (x86_64) only**. Windows and macOS are not supported
(it depends on GNOME/mutter, GTK 4, GStreamer and VA-API).

### Install (x86_64)

Prebuilt binary, dependencies through pacman, apt or dnf:

```sh
# on the GNOME machine (server: gains a monitor)
curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh | sh -s -- server
# on the PC that lends its screen (client, e.g. E14)
curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh | sh -s -- client
```

Installs to `~/.local/bin/tonari`. `server` installs a systemd user service;
`client` adds a desktop entry.

From source (Rust 1.92+, GTK 4 and GStreamer development files):

```sh
cargo install --git https://github.com/hjosugi/tonari
tonari setup server   # or: tonari setup client
```

### Update

Run the same install command again; it replaces the binary with the latest
release.

```sh
curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh | sh -s -- server   # or: client
```

### Uninstall

```sh
# server role: stop and disable the service
systemctl --user disable --now tonari.service

# server role: remove the service unit
rm -f ~/.config/systemd/user/tonari.service
systemctl --user daemon-reload

# client role: remove the desktop entry
rm -f ~/.local/share/applications/io.github.hjosugi.tonari.desktop

# remove the binary, config and state (both roles)
rm -f ~/.local/bin/tonari
rm -rf ~/.config/tonari ~/.local/state/tonari
```

## Use

```sh
tonari connect my-desktop          # host name, IP address or Tailscale name
```

Set a default host to start it from the app grid or a shortcut:

```ini
# ~/.config/tonari/config
[client]
host = my-desktop
```

Example: the neighboring machine E14 (ThinkPad X13) as the default, per the
knowledge note in hjosugi/dotfiles (2026-12-14-tonari-virtual-monitor.md):

```ini
# ~/.config/tonari/config
[client]
host = e14
```

```sh
tonari probe e14 --seconds 5   # windowless connectivity, fps and RTT check
tonari connect                 # fullscreen; Ctrl+Alt+Shift+D returns to this PC
```

`tonari probe` opens no window and prints frame rate and round-trip time, so
run it first to verify connectivity.

The window opens fullscreen on the first monitor and shows the new remote
monitor. Arrange it in the server's display settings like any other monitor.

| keys (client) | action |
|---|---|
| Ctrl+Alt+Shift+D | back to this PC (minimize; video pauses, the monitor stays) |
| Ctrl+Alt+Shift+Q | disconnect and remove the monitor |
| Ctrl+Alt+Shift+X | toggle fullscreen |
| Ctrl+Alt+Shift+S | show frame rate, bitrate and round trip time |
| Super+Esc | GNOME: give system shortcuts back to the local desktop |

The first time the window takes focus, GNOME asks whether tonari may inhibit
system shortcuts; allow it to send Super and Alt+Tab across, or start with
`--no-grab`. `tonari toggle` (or starting `tonari connect` again) shows or
hides a running window, handy for a global shortcut.

### Options and config

Everything on the command line can also live in `~/.config/tonari/config`
under `[client]` or `[server]`:

| key | default | |
|---|---|---|
| `[client] host` | | server to connect to |
| `[client] monitor` | 0 | local monitor to use |
| `[client] size`, `refresh` | the local monitor's | remote monitor mode, e.g. `2560x1440` |
| `[client] windowed`, `grab_shortcuts`, `stats` | false, true, false | |
| `[server] listen`, `port` | 0.0.0.0, 7290 | TCP for control, UDP for video, same port |
| `[server] allow` | | extra networks, e.g. `192.168.1.0/24` |
| `[server] bitrate` | 20000 | kbit/s, CBR |
| `[server] codec` | h264 | or h265 |
| `[server] grace` | 20 | seconds a monitor waits for its client to return |
| `[server] max_clients` | 4 | one monitor per client |

## Security

The server accepts Tailscale addresses (100.64.0.0/10, fd7a:115c:a1e0::/48)
and nothing else unless you add networks with `--allow` / `[server] allow`.
Tailscale authenticates and encrypts both ends. Traffic from an allowed LAN
network is **not encrypted**: anyone who can read it sees the screen and the
keystrokes. Allow a LAN only on a network you trust. Loopback is not allowed
by default because on a shared machine another user could connect to it.

If the server runs firewalld, open the port where the client arrives from,
for example `sudo firewall-cmd --zone=trusted --add-interface=tailscale0 --permanent`
or `--add-port=7290/tcp --add-port=7290/udp`.

**Only the Tailscale path is secure.** Traffic from an allowed LAN is not
encrypted. Application-layer encryption (#11), audit logging (#12) and FIPS
140-2/3 compliance (#13) are open issues. Do not deploy tonari in environments
with strict requirements (government etc.) until those land.

## Troubleshooting

- `tonari doctor` on both machines.
- `tonari probe HOST` connects without a window and prints frame rate, bitrate
  and round trip time; `--snapshot frame.png` saves what the monitor shows.
- Server logs: `journalctl --user -u tonari -f`; more detail with
  `tonari -vv serve`.
- Picture freezes for a moment now and then on Wi-Fi: packets were lost and
  the client waited for a keyframe. Lower `bitrate`, move to 5 GHz or a cable,
  and make sure `net.core.rmem_max` is at least 2 MiB on the client (doctor
  checks).

## Development

```sh
cargo test
cargo build --release --bins --examples
scripts/e2e.sh     # nested headless mutter: monitor, video, input, latency
```

`scripts/e2e.sh` runs a separate headless mutter on its own D-Bus session, so
it does not touch the desktop you are using. It needs a VA-API GPU.

## License

MIT
