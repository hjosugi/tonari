# tonari

[日本語](README.ja.md)

tonari lends the screen, keyboard and mouse of one Linux PC to a GNOME machine
next to it. The GNOME machine sees an extra monitor, as if a wireless display
had been plugged in, and the lending PC's keyboard and mouse drive it. You can
also mirror selected screens of the existing session.
To move documents between PCs while you work, [copy and paste files](#sharing-files)
or drag them into another viewer without opening a separate transfer app.

The [Japanese display guide](https://github.com/hjosugi/tonari/tree/main/docs/display-guide)
compares 18 products, explains video recovery with an interactive latency
calculator and includes narrated chapters. Open `tonari-display-guide.html`
from the [release assets](https://github.com/hjosugi/tonari/releases) in a
browser. The guide and audio work offline.

```
 GNOME machine (server)                          the PC next to it (client)
 ┌──────────────────────────────┐               ┌──────────────────────────────┐
 │ mutter: virtual monitor      │  H.264 / RTP  │ fullscreen window, VA-API    │
 │   → PipeWire → VA-API encode │ ────────────► │ decode, DMA-BUF to the       │
 │                              │ AES-GCM/UDP   │ compositor                   │
 │ mutter remote desktop API    │ ◄──────────── │ keyboard, clicks, scrolling, │
 │   ← keys, buttons, pointer   │ TLS 1.3/JSON  │ pointer position             │
 └──────────────────────────────┘               └──────────────────────────────┘
```

## Mirror the primary screen

Update both ends to 0.2.1 or later and pair the devices. On the server add
`allow_mirror = true` under the existing `[server]` in `~/.config/tonari/config`
and run `systemctl --user restart tonari.service`. This lets every paired
client see and control the primary screen.

Run either command on the client.

```sh
tonari connect e14 --mirror --windowed
tonari connect e14 --mirror --size 1280x720   # downscale the video on the GPU
```

**Ctrl+Alt+Shift+M** reconnects in the other mode. Switching to mirror removes
the virtual output and moves its windows to another monitor. Mirroring preserves
the server's resolution and refresh rate. The stream fits inside the requested
size and keeps its aspect ratio. Reconnect after changing the monitor layout.
An idle desktop sends fewer frames.

### Mirror just screens 1 and 5

Use 0.8.0 or later on both PCs. On the server, set
`allow_displays = true` alongside `allow_mirror = true` in `[server]` and
restart the service. This gives **every paired client** access to the other
active displays. Choosing fewer displays on the viewer leaves the host permissions unchanged.

In the gear menu under **画面**, check **ミラーのみ**, select screens 1 and 5,
choose their local destinations and save. Uncheck **ミラーのみ** to add a
virtual screen alongside the mirrors. Mirror-only mode with no selection
uses the primary screen.

```sh
tonari displays e14
tonari connect e14 --mirror-monitors 1,5 --windowed
tonari connect e14 --mirror-monitors 1@0,5@1
tonari connect e14 --extend --monitor 0 --mirror-monitors 5@1
tonari connect e14 --extend --relative-to 3 --position top --edge auto
```

- Select by connector or **one-based** number from `tonari displays`, ordered
  left to right, then top to bottom at the same x. GNOME's numbers may differ.
  Saved selections use connector names. Missing connectors stay unavailable.
- After `@`, local indices start at **zero**, like `--monitor`. Without a
  destination the first view uses the default monitor and extra mirrors open
  in windows. The extension is first when present. Use `--windowed` for all.
- Each view takes one of the server's `max_clients` slots (default 4).
  The first window owns edge switching and closes the group on exit.
  View-only applies to the whole group.

## What makes it feel local

- **Extended mode creates a monitor on demand.** When a client connects, mutter adds a
  virtual monitor of exactly the client's resolution and refresh rate; when it
  leaves, the monitor goes away. A dropped connection keeps the monitor for a
  grace period (20 s) so a Wi-Fi hiccup does not shuffle your windows.
- **See the remote cursor.** Servers from 0.3.0 include the cursor in the
  video, including text and resize cursors. To see movement immediately,
  enable the local pointer too. Older servers use the local pointer.
- **Click the video to send keys.** Physical key codes use the server's
  keyboard layout and input method. Moving off the picture or switching
  windows releases keys and restores local shortcuts. Click again to resume.
  If you hold Alt while clicking back in, it applies to the next key.
- **Short pipeline.** GPU capture (DMA-BUF) → VA-API encode with no B-frames,
  one reference frame and a small buffer → RTP over UDP → VA-API decode →
  DMA-BUF straight into GTK and the compositor. In-order packets go straight
  to the decoder. The receiver waits briefly only when it detects a gap.

## Measured latency

The table is the 0.1 baseline. A separate encrypted 720p run on the same machine measured 24 ms median and 26 ms p95 across 299 frames.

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

### Measuring an extended display across two computers

Unpack the matching Linux release archives (0.7.0 or later) on both paired
computers. Run these commands from the extracted directories. The server
needs Mutter and a VA-API encoder. Both TCP and UDP must reach port 7391.

```sh
# Server, in a separate headless Mutter session
./scripts/measure-server.sh "$(tailscale ip -4)" 7391 ./tonari

# Client, within two minutes. Replace e14 with the paired Tailscale name.
./tonari probe e14 --port 7391 --size 1280x720 --refresh 90 --seconds 60 --latency
```

The helper uses the server's existing pairing and exits after one probe.
It paints a clock and draw number on a private virtual display. The probe
estimates the difference between monotonic clocks at the midpoint of the
shortest control round trip. Path asymmetry can shift the result by up to
half that RTT, plus clock drift and millisecond rounding. Use matching
builds for the server, clock and probe. Older servers still support a
regular probe without `--latency`.

Compare p50 and p95 with the control RTT, keyframe requests per minute
and packet recovery. Missing draw numbers count gaps between readable
frames, including skipped captures and unreadable barcodes. Repeated frames
count once. The measurement ends at decode and excludes display scanout.

## Requirements

| | server (gains a monitor) | client (lends its screen) |
|---|---|---|
| desktop | GNOME on Wayland (mutter). Tested with 51; needs the fixed-mode virtual monitors of recent mutter (GNOME 50 or newer) | any Linux desktop, Wayland or X11 |
| libraries | GStreamer 1.24+ with the PipeWire and VA plugins, good and bad plugin sets | GTK 4.14+, GStreamer 1.24+ with the gtk4 sink, good and bad sets, VA plugin |
| GPU | VA-API H.264 (or HEVC) encoder: AMD (Mesa), Intel | VA-API decoder; falls back to the CPU via gst-libav |
| network | reachable from the client. Tailscale is allowed by default | |

`tonari doctor` checks all of this and names the package to install.

## Install, update, uninstall

The Linux installer selects the x86_64 or aarch64 archive using `uname -m`.
If the [release](https://github.com/hjosugi/tonari/releases) has no matching
archive, build from source. ARM servers also need a VA-API encoder.

### Install

Prebuilt binary, dependencies through pacman, apt or dnf:

```sh
# on the GNOME machine (server: gains a monitor)
curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh | sh -s -- server
# on the PC that lends its screen (client)
curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh | sh -s -- client
```

Installs to `~/.local/bin/tonari`. `server` installs a systemd user service;
`client` adds a desktop entry.

Arch users can [build tonari-bin](packaging/aur/tonari-bin/) from the release
archives pinned in the PKGBUILD. Use pacman to upgrade or remove the package.

From source (Rust 1.92+, OpenSSL 3+, GTK 4 and GStreamer development files):

```sh
cargo install --git https://github.com/hjosugi/tonari
tonari setup server   # or: tonari setup client
```

### Update

```sh
tonari update
```

The updater detects the installed roles, checks the archive SHA-256 and
replaces the binary while preserving settings and keys. An active server
restarts, interrupting connections. Relaunch open clients. For the first
upgrade from 0.1, run `./update.sh` in this checkout or repeat the install
command above.

### Uninstall

Close the client first, then run

```sh
tonari uninstall
```

**This also removes settings, pairing keys, the client ID and local audit files
by default.** Use `tonari uninstall --keep-data` to preserve these for a
reinstall. System packages, system journal entries and unrelated files remain.
Remove trust entries on the other machine separately.

From a checkout you can also run `./install.sh server` or `./install.sh client`,
`./update.sh` and `./uninstall.sh`. Reuse the same `TONARI_BIN_DIR` and XDG
paths for custom installations.

### Pairing and upgrading from 0.1

Update both ends and relaunch the client. Older versions cannot connect.
Run `tonari identity` on each machine. Verify the SHA-256 public key fingerprints
in person or over an authenticated channel. Keep each private
`~/.config/tonari/identity.pem` on its own machine.

In the checkout or an unpacked release, supply verified fingerprints for
the opposite ends. The server helper restarts the installed user service
when its configuration changes.

```sh
./pair.sh server "$CLIENT_FINGERPRINT"       # on the server
./pair.sh client e14 "$SERVER_FINGERPRINT"  # on the client
tonari probe e14                            # on the client
```

#### Manual pairing

Add these entries to the respective `~/.config/tonari/config` files, replacing
each placeholder with the other machine's 64 hex digits.

```ini
# Server. Separate multiple client fingerprints with commas.
[server]
clients = <client fingerprint>
```

```ini
# Client. Use the exact name you pass to connect or probe.
[peers]
e14 = <server fingerprint>
```

Run `systemctl --user restart tonari.service` on the server, then
`tonari probe e14` on the client. Remove a client's fingerprint and restart
the service to revoke access.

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

Example: the neighboring machine E14 as the default, per the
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
| Ctrl+Alt+Shift+Q | disconnect and exit |
| Ctrl+Alt+Shift+, | open settings |
| Ctrl+Alt+Shift+M | switch between extended and mirror mode |
| Ctrl+Alt+Shift+X | toggle fullscreen |
| Ctrl+Alt+Shift+S | toggle video and network statistics |
| Ctrl+Alt+Shift+Z | toggle view-only mode |
| Super+Esc | GNOME: give system shortcuts back to the local desktop |

After a click in the video, GNOME may ask for permission to forward system
shortcuts. Allow it to send Super and Alt+Tab across, or start with
`--no-grab`. `tonari toggle` (or starting `tonari connect` again without
display options) shows or hides a running window, handy for a global shortcut.

### Move to the adjacent PC

Update both ends to 0.4.0 or later. Enable `allow_mirror = true` in the host's
`[server]` section only if **all paired clients** may view and control the
primary display. In Settings → 入力と共有, enable screen-edge switching and
save the position. Grant input sharing through the local GNOME prompt.

- With `tonari connect e14 --extend --edge auto`, tonari follows the host's
  GNOME Displays layout across all shared displays touching the extension.
  Each shared part of an edge can lead to a different monitor. The viewer
  switches only at exposed edges, leaving local monitor seams free.
- For a mirror or ambiguous layout, choose the other PC's position relative
  to this PC, e.g. `tonari connect e14 --mirror --edge left`. Automatic mode
  waits for a known layout.
- Move through that edge to control the other PC with your mouse and keyboard.
  A minimized viewer keeps video paused while you work. Move back toward this
  PC or press **Ctrl+Alt+Shift+D** or **Super+Esc** to return.
  Use `--no-edge` to disable switching for one session.
- An Alt press in the active viewer carries across the edge. When the viewer
  is minimized or another app has focus, press Alt after crossing.
- A fullscreen mirror keeps the pointer in its window, because the picture
  already covers this screen. Edge switching resumes when the mirror is shown
  in a window or minimized. An extended monitor switches in fullscreen too.
- Starting with 0.4.1 the first and last 48 logical pixels of the edge
  (at most a quarter of its length each) stay local for GNOME hot corners
  and window buttons. Uncheck **画面の隅では切り替えない** to use the entire edge.

### View only

Start with `tonari connect e14 --mirror --view-only` or press **Ctrl+Alt+Shift+Z**
in the viewer to toggle without interrupting video. If controlling the other
PC through an edge, first return with **Ctrl+Alt+Shift+D**.

- View-only mode stops mouse and keyboard forwarding, screen-edge switching
  and clipboard exchange in both directions. After restoring control, click
  the video before typing.
- It survives reconnects. Save **閲覧専用** in settings to keep the preference
  for future sessions. This prevents accidental input on this client. It
  does not restrict the permissions of paired devices on the host.

### Settings and clipboard

Use the gear button at the top left or move the pointer to the top center
in fullscreen. Escape cancels changes.

- Drag the window edges for a proportional fit. Changing the resolution or
  mirror mode reconnects. This resizes the virtual display in extended mode
  and may move its windows. In mirror mode it caps the video resolution.
- **切断** disconnects and leaves the window open. **再接続** reconnects.
  **終了** quits. Automatic retries only apply to connection failures.
- **保存して適用** saves preferences for the host and port in
  `~/.local/state/tonari/view-*.ini`. Command line flags override saved
  preferences, which override `[client]` defaults. Use `--extend` to override
  a saved mirror preference.

### Pointer lag on an extended display

Start with a smaller display and a locally drawn pointer. Click the video
and make sure view-only mode is off.

```sh
tonari connect e14 --extend --size 1280x720 --refresh 60 --cursor local --no-edge --stats
```

- Choose `--cursor local` for immediate feedback from the viewer's mouse.
  Use `both` if you also use the host mouse, or `remote` to see only the
  host pointer and its shape. Older hosts may still embed a second cursor.
- The gear lets you choose a local monitor, placement, resolution, refresh
  in Hz (blank for automatic), cursor and bitrate cap. Repeating `connect`
  for the same endpoint applies explicit display options to the open window.
  For example, run `tonari connect e14 --size 1920x1080 --refresh 59.94 --max-bitrate 8000`.
  Changing the display mode or cursor embedding reconnects.
- `--position right` places the new screen to the right of the host primary.
  The host must opt in with `[server] allow_position = true` or
  `serve --allow-position`. Use `--relative-to DP-1` to select a different
  reference monitor. Temporary placement preserves existing relative positions.
  Occupied positions and cloned layouts keep GNOME's placement.
- With that layout, move the host mouse past its right edge. To move the
  viewer mouse back to the host, enable the screen edge permissions above
  and replace `--no-edge` with `--edge auto` or `--edge left`.

### Video and network settings

With both ends on 0.4.1 or later, open the gear → **映像と通信** and save
changes without reconnecting. Older hosts still benefit from local reordering.

- **Ctrl+Alt+Shift+S** shows frame rate, received bitrate, the latest control
  round trip and the peak of up to 30 recent samples. Packet totals since
  connection count gaps filled by reordering, FEC or retransmission (復旧) and
  packets still missing at the deadline (欠落). A static screen can have a low fps.
- Set a per-host bitrate cap, for example 5 or 8 Mbit/s on busy Wi-Fi.
  The server's limit always applies. Adaptive mode lowers the encoder target
  after sustained high round trips or repeated recovery requests, then raises
  it gradually on a stable link. Live rate changes require encoder support.
- For gaps of up to 16 packets, the receiver can request missing video over
  TLS. The host caches the last 128 sealed datagrams for this connection and
  resends any one at most once within 150 ms. The receiver budgets 16 ms to
  fill the gap, requests a keyframe on failure, and discards late arrivals.
- Fast pointer motion is coalesced before encryption. A click or keystroke
  immediately flushes the latest coordinates before the event.

### Forward error correction on Wi-Fi

On a host built with FEC support, set `fec = true` in `[server]` and restart
the service, or use `tonari serve --fec`. Check for `video FEC: on` in
`tonari probe HOST`. Older peers keep their existing video format.

Each group of 2–16 RTP packets in one frame adds one encrypted parity
datagram. This adds one packet per 16 in a full group, proportionally more
for short groups. Singletons are sent alone. If one packet is missing and
parity arrives in time, the client can reconstruct it without a round trip.
Larger gaps still use the existing repair and keyframe paths. Leave FEC off
on links with very little spare bandwidth.

For a repeatable test, `tonari probe HOST --drop-every 100` discards every
100th incoming UDP datagram at the receiver, including parity and retries.
The simulated drop count can exceed the number of lost media packets.

### Clipboard

To exchange clipboard data, update both ends to 0.3.0 or later. Set
`clipboard = true` in `[server]`, run `systemctl --user restart tonari.service`
and enable **クリップボードを共有** in client settings. You can also start
both ends with `--clipboard`.

- Ctrl+V, Ctrl+Shift+V and Shift+Insert send local data. New copies on the
  server replace the local clipboard. Connecting alone sends no clipboard data.
- Only the focused session shares UTF-8 text or PNG images up to 1 MiB each.
  Data travels on the TLS control connection and is excluded from logs.
- Other apps on the host can also copy sensitive data during a session.
  Turn off sharing before handling secrets or start with `--no-clipboard`.

### Sharing files

Use 0.10.0 or later on both ends. Only if **all paired clients** may transfer
files, set both `clipboard = true` and `files = true` in the host's
`[server]` section and restart the user service, or run
`tonari serve --clipboard --files`. `tonari doctor` on the host says whether
its config file allows transfers. If a host does not allow them, the
viewer says so once when you copy files there. Enable clipboard sharing in the
viewer. View-only mode and turning sharing off stop transfers, and the name in
the title bar goes away.

Copy on one computer and paste on the other. Files and folders cross **when
something pastes them, as they are at that moment**; copying alone sends
nothing.

- **To the host**, copy locally, then press Ctrl+V in GNOME Files inside the
  viewer or choose Paste from its right-click menu. The application on the host
  waits until the files arrive and then pastes them. You can work on something
  else meanwhile.
- **From the host**, copy or cut inside the viewer the way you normally do
  (Ctrl+C, Ctrl+X or the right-click menu), then paste locally. The title bar
  names what was copied, and you can drag that name into a local folder. In
  fullscreen there is no title bar, but pasting locally works the same. A cut
  becomes a copy: the originals stay on the host. Paste before you disconnect;
  closing tonari before anything was pasted shows a notification.
- **Between two hosts**, tile `tonari connect A --mirror --windowed` and
  `tonari connect B --mirror --windowed` (Ctrl+Alt+Shift+X leaves fullscreen).
  Copy on A and paste on B, or drag the name in A's title bar onto B's video.
- **Dragging** local files onto the video saves them under the host's
  Downloads/tonari, wherever you let go, numbering names already taken. Drops
  made during a transfer are sent one after another.
  A drag inside the host's screen cannot carry anything out. Letting go outside
  the viewer window calls it off, and nothing moves on the host (this also
  cancels a text selection or window move pulled past the window). Letting go
  inside the window but off the video acts at the edge of the host's screen.

The last copy wins. What reaches you from the host is what you copy while using
the viewer; something copied there while you are in another window stays there
for pasting on the host. After you copy something on the host, copying the very
same local files again cannot be told apart, so Ctrl+V pastes the host's; the
button that appears then pastes the local ones.

A transfer that takes a while shows its progress and remaining time. Cancel
stops the one on screen; what waits behind it still goes. When the window is not
in front, a desktop notification says so. Closing the window during a transfer
asks first, and the question goes away if the transfer finishes. Links and
special files, inside folders or among the selection, are left out, and the count
is shown. One batch holds up to 20,000 files and folders. Files stream over TLS and appear after size and SHA-256
verification, keeping their modification time. Allow 64 MiB of free space beyond
the batch size. After cancellation or disconnect, start the transfer again.
Files received for pasting are kept in `~/.cache/tonari/clipboard` on the
receiving computer and removed at the next transfer once a day old (a batch you
saved edits into is kept). Files saved by dragging are never removed. With
several hosts open, `tonari toggle` acts on the window used last.

If one end runs 0.9.0, it behaves as 0.9.0 did: files are sent at Ctrl+C or
Ctrl+V, folders are not taken, a batch holds 128 files, and the host's
right-click Paste does not fetch local files.

### Options and config

Everything on the command line can also live in `~/.config/tonari/config`
under `[client]` or `[server]`:

| key | default | |
|---|---|---|
| `[client] host` | | server to connect to |
| `[client] monitor` | 0 | local monitor to use |
| `[client] size`, `refresh` | the local monitor's | remote monitor mode, e.g. `2560x1440` |
| `[client] windowed`, `grab_shortcuts`, `stats` | false, true, false | |
| `[client] reconnect` | true | `--no-reconnect` disables retries |
| `[client] cursor` | remote | remote, local, both. `--local-cursor` and legacy `local_cursor = true` select both |
| `[client] mirror_monitors` | empty | selected mirrors, e.g. `DP-1@0,HDMI-1@1` |
| `[client] relative_to` | primary | reference display for extension |
| `[client] position` | auto | new display beside the chosen host monitor (auto, left, right, top, bottom) |
| `[server] files` | false | allow file transfers with clipboard sharing |
| `[client] clipboard`, `[server] clipboard` | false, false | both ends must opt in |
| `[client] view_only` | false | start in view-only mode |
| `[client] protect_corners` | true | keep screen corners local |
| `[client] edge_switch`, `edge_position` | false, auto | switch at the screen edge (auto, left, right, top, bottom) |
| `[client] mirror` | false | request a mirror on connect |
| `[server] allow_mirror` | false | let paired clients request a mirror |
| `[server] allow_displays` | false | include non-primary displays in permitted sharing and placement |
| `[server] allow_position` | false | let paired clients position their new display |
| `[server] mirror` | false | always share the primary screen |
| `[server] listen`, `port` | 0.0.0.0, 7290 | TCP for control, UDP for video, same port |
| `[server] allow` | | extra networks, e.g. `192.168.1.0/24` |
| `[server] bitrate` | 20000 | maximum video bitrate in kbit/s |
| `[server] target_usage` | 2 on Radeon H.264, 6 elsewhere | VA encoder preset (1–7) |
| `[server] rate_control` | auto | auto, cbr, vbr. Auto uses VBR on supported Radeon H.264 encoders with adaptation enabled, CBR elsewhere |
| `[server] adaptive_bitrate` | true | false or `serve --fixed-bitrate` locks the rate and disables viewer caps |
| `[client] max_bitrate` | 0 | per-host cap in kbit/s, 0 uses the server limit |
| `[client] adaptive_bitrate`, `repair` | true, true | adjust bitrate and request missing packets |
| `[server] fec` | false | send parity to compatible clients |
| `[server] codec` | h264 | or h265 |
| `[server] grace` | 20 | seconds a monitor waits for its client to return |
| `[server] max_clients` | 4 | maximum concurrent views |
| `[server] keep_awake` | true | hold a logind sleep inhibitor while a client is ready |

### Reconnecting after sleep

The viewer retries by default once the host wakes and its network returns.
If the existing GNOME session allows sharing the lock screen, use
`tonari connect e14 --mirror`, click the video and enter your usual password.
The server pauses clipboard sharing while the screen shield is active.
Unlocking the session also gives anyone at the host access to the desktop.

GNOME normally stops screen sharing on lock. If you see
`Session creation inhibited`, unlock the host locally. Before opting into
[Allow Locked Remote Desktop](https://extensions.gnome.org/extension/4338/allow-locked-remote-desktop/),
consider that it affects other screen sharing applications too. The host must
already be awake and signed in. tonari cannot wake a suspended PC or start a
new session at the system login screen.

### Sleep inhibition during a connection

Once the display and UDP route are ready, the server requests a systemd-logind
sleep inhibitor per paired connection. It stays active during idle periods and
video pauses. Disconnecting releases it even during monitor grace. Screen lock
and lid handling stay unchanged. Leave
automatic suspend enabled with `keep_awake = false` under `[server]` or by
starting `tonari serve --allow-sleep`.

Check current locks and their history on the host. If the request fails, the
session continues under normal host power policy. A crash releases the lock
without necessarily logging the release.

```sh
systemd-inhibit --list --no-pager | grep -F tonari
journalctl --user -u tonari.service --since today -o json-pretty \
  TONARI_EVENT=sleep_inhibited TONARI_EVENT=sleep_inhibit_failed TONARI_EVENT=sleep_released
```

For jobs that should keep the host awake after disconnect, wrap the job itself
on the host, e.g. `systemd-inhibit --what=sleep --why="Build" cargo build --release`.

## Security

Each paired client can control the entire GNOME session. The default network
filter allows Tailscale address ranges. On a LAN, limit `--allow` or
`[server] allow` and firewall access to TCP and UDP 7290 to the intended peer.

On every path, control and input use mutually pinned TLS 1.3. A TLS exporter
binds separate video and UDP punch keys to the connection and client ID.
When both ends run OpenSSL 3.5 or newer, the key agreement combines P-256 with
ML-KEM-768, so traffic recorded today stays private against a later quantum
computer. Otherwise it is P-256 alone. `tonari probe`, the statistics overlay
and the server log name the one in use, and `tonari doctor` reports whether
this machine can offer it. Device identities remain ECDSA P-256 signatures.
AES-256-GCM authenticates and encrypts entire encoded RTP packets and punches.
Receivers discard replays. Addresses, traffic volume and timing remain visible.
Compromised endpoints and privileged local recorders are outside this protection.
Regulated deployments require separate assessment.

### Audit log

The server emits authenticated connect, disconnect, monitor creation and
removal, and sleep inhibition events to journald. Run
`journalctl --user -u tonari.service -o json-pretty TONARI_EVENT=disconnect`
for timestamps, session and client IDs, key fingerprints, addresses, geometry,
refresh rate and the total number of input events dispatched to Mutter after
coalescing motion. Key contents and pointer coordinates are excluded.

Set `audit = file` under `[server]` to also append owner-only JSON Lines to
`~/.local/state/tonari/audit.jsonl`. The previous 10 MiB generation is kept
with suffix `.1`. Treat addresses as sensitive. Forward the journal to a
separately administered collector if you require tamper resistance.

### FIPS mode

Configure the system OpenSSL 3.x FIPS provider and the default `fips=yes`
property **before generating identities**. Check both ends with
`tonari doctor --fips`, including the service's environment. Require this policy
with `--fips` or the config below. A missing provider or policy prevents
startup. The kernel FIPS flag or OpenSSL FIPS defaults also trigger enforcement.

```ini
[security]
fips = true
```

In this mode TLS 1.3 uses P-256 ECDHE, ECDSA and AES-256-GCM, and the ML-KEM
hybrid is not offered. The FIPS provider generates UDP encryption IVs
internally. Deployments requiring ML-KEM are unsupported. The local check
cannot attest to the remote configuration.

**tonari has no FIPS 140-2/3 certification.** Validation applies to specific
cryptographic modules under their documented operating conditions. Verify the
installed module, certificate and security policy against the
[OpenSSL guide](https://docs.openssl.org/3.0/man7/fips_module/) and
[CMVP](https://csrc.nist.gov/projects/cryptographic-module-validation-program/validated-modules/search).
Release builds link to system OpenSSL 3. The check excludes Tailscale, GTK,
GStreamer and VA-API.

## Troubleshooting

- `tonari doctor` on both machines.
- `tonari probe HOST` connects without a window and prints frame rate, bitrate
  and round trip times (median, p95, max), recovered packets and remaining gaps.
  Use `--snapshot frame.png` to save what the monitor shows.
- Server logs: `journalctl --user -u tonari -f`; more detail with
  `tonari -vv serve`.
- For occasional freezes on Wi-Fi, check the recovery counts and enable
  adaptive rate control and packet repair. Lower the cap, try 5 GHz or a cable,
  and make sure `net.core.rmem_max` is at least 2 MiB on the client (doctor
  checks).

## Development

```sh
cargo test
cargo test --release packet_cost -- --ignored --nocapture
cargo build --release --bins --examples
TONARI_FILES_E2E=1 scripts/desktop-e2e.py  # copy and drag across three isolated desktops
scripts/desktop-e2e.py  # controls, sharing and selective mirrors, needs PyGObject and wl-clipboard
TONARI_EDGE_E2E=1 scripts/desktop-e2e.py  # isolated GNOME 51, rearrange both desktops during InputCapture
TONARI_E2E_SLEEP=1 scripts/e2e.sh
TONARI_E2E_FEC=1 TONARI_E2E_DROP_EVERY=100 scripts/e2e.sh
TONARI_E2E_MIRROR=1 scripts/e2e.sh  # mirror, pointer scaling, mode switching
scripts/e2e.sh     # nested headless mutter: monitor, video, input, latency
```

`scripts/e2e.sh` runs a separate headless mutter on its own D-Bus session, so
it does not touch the desktop you are using. It needs a VA-API GPU.

## License

MIT
