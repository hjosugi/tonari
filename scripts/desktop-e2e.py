#!/usr/bin/env python3
"""Two disposable GNOME desktops. Requires Mutter, PyGObject and wl-clipboard."""
import base64
import os
import signal
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path

from gi.repository import Gio, GLib

binary = Path(sys.argv[1] if len(sys.argv) > 1 else
              Path(os.getenv("CARGO_TARGET_DIR", "target")) / "release/tonari").resolve()
work = Path(tempfile.mkdtemp(prefix="tonari-desktop-"))
print("work dir", work, flush=True)
port = os.getenv("TONARI_DESKTOP_PORT", "7392")
jobs = []
rd = "org.gnome.Mutter.RemoteDesktop"


def launch(args, env, name, **kw):
    with (work / name).open("ab") as log:
        job = sp.Popen(args, env=env, stderr=log, stdout=kw.pop("stdout", log),
                       start_new_session=True, **kw)
    jobs.append(job)
    return job


def wait_for(check, timeout=10):
    for _ in range(10 * timeout):
        if check():
            return
        time.sleep(0.1)
    raise AssertionError("timeout waiting for test condition")


class Desktop:
    def __init__(self, role, count=1, portal=False):
        self.role = role
        self.env = dict(os.environ, WAYLAND_DISPLAY=f"tonari-{os.getpid()}-{role}",
                        GTK_A11Y="none", GDK_BACKEND="wayland", GSETTINGS_BACKEND="memory", XDG_STATE_HOME=str(work/role),
                        XDG_CONFIG_HOME=str(work/role))
        if portal:
            self.env.update(XDG_CURRENT_DESKTOP="GNOME", XDG_SESSION_TYPE="wayland",
                            XDG_DATA_HOME=str(work/role), LC_ALL="C.UTF-8")
        for name in ["DISPLAY", "DBUS_SESSION_BUS_ADDRESS", "WAYLAND_SOCKET"]:
            self.env.pop(name, None)
        m = launch(["dbus-run-session", "--", "sh", "-c",
                    'echo "$DBUS_SESSION_BUS_ADDRESS"; exec mutter --headless --wayland '
                    '--no-x11 ' + '--virtual-monitor 1280x720 ' * count +
                    '--wayland-display="$WAYLAND_DISPLAY"'],
                   self.env, role+".log", stdout=sp.PIPE)
        address = m.stdout.readline().decode().strip()
        assert address and address != os.getenv("DBUS_SESSION_BUS_ADDRESS")
        self.env["DBUS_SESSION_BUS_ADDRESS"] = address
        flags = Gio.DBusConnectionFlags
        self.bus = Gio.DBusConnection.new_for_address_sync(
            address, flags.AUTHENTICATION_CLIENT | flags.MESSAGE_BUS_CONNECTION, None, None)
        wait_for(lambda: self.bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                  "org.freedesktop.DBus", "NameHasOwner", GLib.Variant("(s)", (rd,)),
                  None, 0, 1000, None).unpack()[0])
        self.path = self.bus.call_sync(rd, "/org/gnome/Mutter/RemoteDesktop", rd,
                                       "CreateSession", None, None, 0, 3000, None).unpack()[0]
        self.call("Start")
        self.call("NotifyPointerMotionRelative", "(dd)", (0., 0.))
        self.chord(0)
        self.pin = sp.check_output([binary, "identity"], env=self.env, text=True).strip()

    def call(self, method, sig=None, params=()):
        args = GLib.Variant(sig, params) if sig else None
        self.bus.call_sync(rd, self.path, rd+".Session", method, args, None, 0, 3000, None)

    def chord(self, *keys):
        for pressed, codes in [(True, keys), (False, reversed(keys))]:
            for key in codes:
                self.call("NotifyKeyboardKeycode", "(ub)", (key, pressed))
                time.sleep(0.035)
        time.sleep(.35)

    def move(self, x, y):
        self.call("NotifyPointerMotionRelative", "(dd)", (-3000., -3000.))
        time.sleep(.05)
        self.call("NotifyPointerMotionRelative", "(dd)", (float(x), float(y)))
        time.sleep(.12)

    def click(self, x, y):
        self.move(x, y)
        for state in (True, False):
            self.call("NotifyPointerButton", "(ib)", (272, state))
            time.sleep(.08)

    def copy(self, data, mime="text/plain;charset=utf-8"):
        source = work / (self.role+".data")
        source.write_bytes(data)
        with source.open("rb") as f:
            launch(["wl-copy", "--foreground", "--type", mime], self.env, "copy.log", stdin=f)
        time.sleep(.5)

    def paste(self, mime="text/plain;charset=utf-8", timeout=4):
        return sp.check_output(["wl-paste", "-n", "--type", mime], env=self.env, timeout=timeout)

    def monitors(self):
        name = "org.gnome.Mutter.DisplayConfig"
        state = self.bus.call_sync(name, "/org/gnome/Mutter/DisplayConfig", name,
                                   "GetCurrentState", None, None, 0, 3000, None)
        return {m[5][0][0]: m[:2] for m in state.unpack()[2]}


def extension(host, client):
    # Position an actual second output on every side. A single headless
    # output cannot catch lost frames or wrong origins after a layout change.
    primary, = host.monitors()
    connect = [binary, "connect", "127.0.0.1", "--port", port]
    viewer = launch([*connect, "--extend", "--size", "1280x720", "--refresh", "90",
                     "--position", "top", "--cursor", "local", "--no-grab"], client.env, "extend.log")
    wait_for(lambda: "display caps:" in (work/"extend.log").read_text(), timeout=30)
    extra, = host.monitors().keys() - {primary}
    assert host.monitors() == {primary: (0, 720), extra: (0, 0)}, host.monitors()
    log = work/"extra.log"
    logger = launch([binary.parent/"examples/input-logger", log, "--output="+extra],
                    host.env, "extra-window.log")
    wait_for(lambda: log.exists() and "ready" in log.read_text(), timeout=30)
    client.chord(0)

    def cross(dx, dy):
        # Entry into a different surface only produces an enter event.
        # Move one more pixel within it for a motion event.
        host.call("NotifyPointerMotionRelative", "(dd)", (dx - 1, dy))
        time.sleep(.1)
        host.call("NotifyPointerMotionRelative", "(dd)", (1, 0))

    for i, side in enumerate(["--below", "--right-of", "--above", "--left-of"]):
        sp.run(["gdctl", "set", "-L", "-M", primary, "--primary", "-L", "-M",
                extra, side, primary], env=host.env, check=True)
        time.sleep(1)
        x, y = 320 + i * 100, 240 + i * 40
        client.move(x, y)
        wait_for(lambda: f"motion {x},{y}" in log.read_text().splitlines())
        client.click(x, y)
        wait_for(lambda: f"button 1 at {x},{y}" in log.read_text().splitlines())
        # Also cross the shared edge using host-side pointer input.
        positions = host.monitors()
        px, py = positions[primary]
        ex, ey = positions[extra]
        # Use the last click as the origin. Overshooting the entire desktop
        # would clamp the pointer at the edge of the current output.
        cross(px - ex + 450 + i - x, py - ey + 350 - y)
        time.sleep(.1)
        assert f"motion {450 + i},350" not in log.read_text().splitlines()
        cross(ex - px + 50, ey - py - 50)
        wait_for(lambda: f"motion {500 + i},300" in log.read_text().splitlines())
    assert "restarting stalled capture" not in (work/"server.log").read_text()
    logger.terminate()
    logger.wait(timeout=5)
    sp.run([*connect, "--refresh", "60", "--size", "1600x900", "--cursor", "remote", "--position", "left",
            "--max-bitrate", "6500"], env=client.env, check=True, timeout=10)
    wait_for(lambda: "RecordVirtual 1600x900@60.00" in (work/"server.log").read_text())
    wait_for(lambda: (work/"extend.log").read_text().count("display caps:") == 2)
    assert host.monitors()[primary] == (1600, 0), host.monitors()
    viewer.terminate()
    assert viewer.wait(timeout=6) == 0
    wait_for(lambda: len(host.monitors()) == 1)
    print("extended pointer, layout changes and live display options OK")


def edge_switching():
    # Optional: GNOME 51's InputCapture dialog at 1280x720, default font size.
    # The two clicks below are exclusively on the disposable client bus.
    host, client = Desktop("edge-host", 2), Desktop("edge-client", 2, portal=True)
    (work/"edge-host/tonari/config").write_text(f"[server]\nclients = {client.pin}\n")
    (work/"edge-client/tonari/config").write_text(f"[peers]\n127.0.0.1 = {host.pin}\n")
    server = launch([binary, "serve", "--listen", "127.0.0.1", "--port", port,
                     "--allow", "127.0.0.1", "--allow-position", "--allow-mirror",
                     "--allow-displays"], host.env, "edge-server.log")
    wait_for(lambda: "listening on" in (work/"edge-server.log").read_text())
    signals = work/"portal.log"
    launch(["dbus-monitor", "--session", "interface='org.freedesktop.portal.InputCapture'"],
           client.env, signals.name)
    log = work/"edge.log"
    viewer = launch([binary, "connect", "127.0.0.1", "--port", port, "--no-grab",
                     "--edge", "auto", "--extend", "--position", "right",
                     "--relative-to", "2", "--size", "1280x720"], client.env, log.name)
    wait_for(lambda: "display caps:" in log.read_text() and
             "member=Start" in signals.read_text(), timeout=60)
    a, b, extra = sorted(host.monitors(), key=host.monitors().get)
    logs = [work/f"edge-{i}.log" for i in range(2)]
    def logger(name, path):
        job = launch([binary.parent/"examples/input-logger", path, "--output="+name],
                     dict(host.env, GDK_DEBUG="no-portals", GIO_USE_VFS="local"), path.stem+"-window.log")
        wait_for(lambda: path.exists() and "ready" in path.read_text(), timeout=30)
        return job

    windows = [logger(name, path) for name, path in zip([a, b], logs)]
    time.sleep(1)
    client.click(819, 333)
    # GNOME enables Share after the switch animation. On a busy headless
    # compositor the next click can otherwise land on the disabled button.
    time.sleep(1)
    client.click(845, 232)
    wait_for(lambda: "screen edge enabled" in log.read_text())

    def motion(dx, dy, count):
        for _ in range(count):
            client.call("NotifyPointerMotionRelative", "(dd)", (dx, dy))
            time.sleep(.03)
        time.sleep(.15)

    def button(screen, count):
        for state in (True, False):
            client.call("NotifyPointerButton", "(ib)", (272, state))
            time.sleep(.05)
        wait_for(lambda: logs[screen].read_text().count("button 1 at") == count)

    motion(1000, 88, 1)
    motion(-1400, 0, 1)
    assert "member=Activated" not in signals.read_text(), "captured an internal seam"
    client.call("NotifyKeyboardKeycode", "(ub)", (56, True))
    motion(-52, 0, 17)
    button(1, 1)
    client.chord(25)
    client.call("NotifyKeyboardKeycode", "(ub)", (56, False))
    client.chord(25)
    keys = [k for k in logs[1].read_text().splitlines() if k.startswith("key ")]
    assert keys[-2:] == ["key Alt+p", "key p"], keys
    motion(-100, 0, 14)
    button(0, 1)
    motion(100, 0, 20)
    wait_for(lambda: "member=Release" in signals.read_text())
    # Stack the two local displays and use the second left-hand barrier.
    left, right = sorted(client.monitors(), key=client.monitors().get)
    sp.run(["gdctl", "set", "-L", "-M", left, "--primary", "-L", "-M", right,
            "--below", left], env=client.env, check=True)
    wait_for(lambda: "enabled (2 segments)" in log.read_text())
    motion(400, 720, 1)
    client.call("NotifyKeyboardKeycode", "(ub)", (100, True))
    motion(-52, 0, 17)
    button(1, 2)
    client.chord(25)
    client.call("NotifyKeyboardKeycode", "(ub)", (100, False))
    client.chord(25)
    assert logs[1].read_text().count("key Alt+p\n") == 2
    assert logs[1].read_text().count("key p\n") == 2
    motion(100, 0, 7)
    wait_for(lambda: signals.read_text().count("member=Release") == 2)
    assert "double 1040" in signals.read_text().split("member=Release")[-1]
    # Move the extension above the primary. Both physical origins change,
    # so input needs new RecordMonitor paths and the local bottom edge.
    sp.run(["gdctl", "set", "-L", "-M", a, "--primary", "-L", "-M", b, "--right-of",
            a, "-L", "-M", extra, "--above", a], env=host.env, check=True)
    assert host.monitors()[a] == (0, 720), host.monitors()
    wait_for(lambda: log.read_text().count("screen edge enabled") >= 3)
    # Mutter may move fullscreen windows while applying the new layout.
    # Place a fresh target on the connector we expect to enter.
    for window in windows:
        window.terminate()
        window.wait(timeout=6)
    logs[0] = work/"rearranged.log"
    logger(a, logs[0])
    time.sleep(.5)
    motion(0, 100, 8)
    button(0, 1)
    client.chord(25)
    assert "key p\n" in logs[0].read_text() and "key Alt+" not in logs[0].read_text()
    print("both Alt keys survive edge entry and release before the next crossing")
    motion(0, -100, 7)
    wait_for(lambda: signals.read_text().count("member=Release") == 3)
    assert signals.read_text().count("member=Start") == 1
    assert "NotifyPointerMotionAbsolute failed" not in (work/"edge-server.log").read_text()
    viewer.terminate()
    assert viewer.wait(timeout=8) == 0
    server.terminate()
    server.wait(timeout=6)
    print("InputCapture on two displays per side, local and remote rearrangement OK")


def multi_display():
    host, client = Desktop("multi-host", 5), Desktop("multi-client", 2)
    (work/"multi-host/tonari/config").write_text(f"[server]\nclients = {client.pin}\n")
    (work/"multi-client/tonari/config").write_text(f"[peers]\n127.0.0.1 = {host.pin}\n")
    args = [binary, "serve", "--listen", "127.0.0.1", "--port", port, "--allow",
            "127.0.0.1", "--allow-position", "--allow-mirror"]
    address = ["127.0.0.1", "--port", port]
    connect = [binary, "connect", *address, "--no-grab"]
    def displays():
        return [line.split()[1] for line in sp.check_output(
            [binary, "displays", *address], env=client.env, text=True, timeout=10).splitlines()]

    initial = host.monitors()
    expected = sorted(initial, key=initial.get)
    assert len(expected) == 5 and len(client.monitors()) == 2
    restricted = launch(args, host.env, "restricted.log")
    wait_for(lambda: "listening on" in (work/"restricted.log").read_text())
    assert displays() == expected[:1]
    denied = sp.run([binary, "probe", *address, "--mirror-monitor", expected[4], "--seconds", "2"],
                    env=client.env, capture_output=True, text=True, timeout=10)
    assert denied.returncode and "monitor unavailable" in denied.stderr, denied.stderr
    assert "RecordMonitor" not in (work/"restricted.log").read_text()
    restricted.terminate()
    restricted.wait(timeout=6)
    server = launch([*args, "--allow-displays"], host.env, "multi-server.log")
    wait_for(lambda: "listening on" in (work/"multi-server.log").read_text())
    assert displays() == expected
    assert host.monitors() == initial and "Record" not in (work/"multi-server.log").read_text()
    logs = [work/f"out-{i}.log" for i in range(5)]
    for i, name in enumerate(expected):
        launch([binary.parent/"examples/input-logger", logs[i], "--output="+name],
               host.env, f"out-{i}-window.log")
        wait_for(lambda: logs[i].exists() and "ready" in logs[i].read_text(), timeout=30)
    log = work/"multi-view.log"
    viewer = launch([*connect, "--mirror-monitors", "1@0,5@1", "--size", "960x540"],
                    client.env, log.name)
    wait_for(lambda: log.read_text().count("display caps:") >= 2, timeout=45)
    assert host.monitors() == initial
    assert log.read_text().count("mirroring ") == 2
    assert all(f"mirroring {expected[i]}" in log.read_text() for i in (0, 4))
    assert (work/"multi-server.log").read_text().count("RecordMonitor") == 2
    # GDK and Mutter need not enumerate the local outputs in the same order.
    # Click the centre of each and check both the destinations and the scale.
    for x in (640, 1920):
        client.click(x, 360)
    wait_for(lambda: all("button 1 at 640,360" in logs[i].read_text() for i in (0,4)))
    assert all("button" not in logs[i].read_text() for i in (1,2,3))
    sp.run([*connect, "--view-only"], env=client.env, timeout=10, check=True)
    before = [p.read_text().count("button") for p in logs]
    for x in (640, 1920):
        client.click(x, 360)
    assert before == [p.read_text().count("button") for p in logs]
    print("5 host and 2 local displays: mirrors 1 and 5, scaled clicks, opt-in and view-only OK", flush=True)
    sp.run([*connect, "--extend", "--mirror-monitors", "5@1", "--monitor", "0",
            "--relative-to", "3", "--position", "top"], env=client.env, check=True, timeout=15)
    wait_for(lambda: len(host.monitors()) == 6 and log.read_text().count("display caps:") >= 4, timeout=45)
    positions = host.monitors()
    extra, = positions.keys() - initial.keys()
    assert positions[extra] == (initial[expected[2]][0], 0), positions
    assert all(positions[k] == (x, y+540) for k, (x, y) in initial.items()), positions
    assert displays() == expected, "a client output was offered as a mirror"
    # Toggle to mirror-only and back. Neither switch may expose the primary
    # instead of the chosen fifth screen, or forget the additional mirror.
    start = len(log.read_text())
    sp.run([binary, "connect", *address, "--mirror"], env=client.env, check=True, timeout=10)
    wait_for(lambda: len(host.monitors()) == 5 and "display caps:" in log.read_text()[start:])
    assert f"mirroring {expected[4]}" in log.read_text()[start:]
    client.chord(29, 56, 42, 50)
    wait_for(lambda: len(host.monitors()) == 6 and log.read_text()[start:].count("display caps:") == 3)
    assert log.read_text()[start:].count(f"mirroring {expected[4]}") == 2
    assert "mirroring the primary" not in log.read_text()
    viewer.terminate()
    assert viewer.wait(timeout=8) == 0
    wait_for(lambda: len(host.monitors()) == 5)
    print("extension at a selected host monitor, mixed mirrors and mode switching OK", flush=True)

    # The second screen occupies the requested position. A fallback to GNOME
    # should not change the requested position used to match a brief reconnect.
    occupied = [*connect, "--extend", "--position", "right", "--relative-to", "1", "--size", "960x540"]
    viewer = launch(occupied, client.env, "occupied.log")
    wait_for(lambda: "display caps:" in (work/"occupied.log").read_text())
    fallback = host.monitors()
    assert len(fallback) == 6 and all(fallback[k] == v for k, v in initial.items()), fallback
    viewer.kill()
    viewer.wait(timeout=6)
    server_log = work/"multi-server.log"
    wait_for(lambda: "keeping the monitor" in server_log.read_text())
    count = server_log.read_text().count("RecordVirtual")
    viewer = launch(occupied, client.env, "rejoin.log")
    wait_for(lambda: "display caps:" in (work/"rejoin.log").read_text())
    assert host.monitors() == fallback
    assert "reusing the virtual monitor" in server_log.read_text()
    assert server_log.read_text().count("RecordVirtual") == count
    viewer.terminate()
    assert viewer.wait(timeout=8) == 0
    wait_for(lambda: len(host.monitors()) == 5)
    print("occupied position and reuse after an interrupted connection OK", flush=True)

    # Removing the first child must leave the following windows connected.
    # Inserting a window ahead of them must not reuse a reserved client ID.
    start = len(server_log.read_text())
    mirrors = [*connect, "--windowed", "--size", "640x360", "--mirror-monitors"]
    viewer = launch([*mirrors, "1,2,3,4"], client.env, "reuse.log")
    reuse = work/"reuse.log"
    wait_for(lambda: reuse.read_text().count("display caps:") >= 4, timeout=45)
    sp.run([*mirrors, "1,3,4"], env=client.env, check=True, timeout=15)
    wait_for(lambda: "stopping mirror" in server_log.read_text()[start:])
    sp.run([*mirrors, "1,5,3,4"], env=client.env, check=True, timeout=15)
    wait_for(lambda: f"mirroring {expected[4]}" in reuse.read_text()
             and reuse.read_text().count("display caps:") >= 5, timeout=30)
    viewer.terminate()
    assert viewer.wait(timeout=8) == 0
    wait_for(lambda: server_log.read_text()[start:].count("stopping mirror") >= 5)
    assert server_log.read_text()[start:].count("RecordMonitor") == 5
    assert all(reuse.read_text().count(f"mirroring {name}\n") == 1 for name in expected)
    print("unchanged mirrors stayed connected when removing and inserting a window OK", flush=True)
    server.terminate()
    server.wait(timeout=6)


def inactive_anchor(host, client):
    # A saved anchor may be unplugged while placement and manual edge
    # switching are off. It must become required again for explicit placement.
    cfg = work/f"{client.role}/tonari/view-127.0.0.1-{port}.ini"
    cfg.write_text("[client]\nrelative_to = DP-unplugged\nposition = auto\n")
    args = [binary, "connect", "127.0.0.1", "--port", port, "--extend", "--no-edge", "--no-grab"]
    viewer = launch(args, client.env, "unplugged.log")
    log = work/"unplugged.log"
    wait_for(lambda: "display caps:" in log.read_text() or "monitor unavailable" in log.read_text(), timeout=30)
    assert "display caps:" in log.read_text(), log.read_text()[-180:]
    sp.run(args, env=client.env, check=True, timeout=10)
    denied = sp.run([*args, "--position", "left"], env=client.env,
                    capture_output=True, text=True, timeout=10)
    assert denied.returncode > 0 and "window refused" in denied.stderr, denied.stderr
    # A new explicit choice is checked immediately, even before placement.
    denied = sp.run([*args, "--relative-to", "2"], env=client.env,
                    capture_output=True, text=True, timeout=10)
    assert denied.returncode > 0 and "window refused" in denied.stderr, denied.stderr
    sp.run([*args, "--relative-to", "1"], env=client.env, check=True, timeout=10)
    assert len(host.monitors()) == 2 and "link closed:" not in log.read_text()
    viewer.terminate()
    assert viewer.wait(timeout=8) == 0
    wait_for(lambda: len(host.monitors()) == 1)
    cfg.unlink()
    print("unplugged placement anchor ignored only when unused OK", flush=True)


def screen_shield(host, client, args, args_client):
    # Standalone Mutter has no GNOME Shell. Export only the shield's status
    # on the disposable host bus, never lock or unlock the real desktop.
    name = "org.gnome.Shell.ScreenShield"
    path = "/org/gnome/ScreenSaver"
    iface = "org.gnome.ScreenSaver"
    node = Gio.DBusNodeInfo.new_for_xml(f"""
        <node><interface name="{iface}">
          <method name="GetActive"><arg type="b" direction="out"/></method>
        </interface></node>""")
    queried = False

    def get_active(bus, sender, path, interface, method, params, invocation):
        nonlocal queried
        invocation.return_value(GLib.Variant("(b)", (True,)))
        queried = True

    def change(active):
        host.bus.emit_signal(None, path, iface, "ActiveChanged", GLib.Variant("(b)", (active,)))
        host.bus.flush_sync(None)
        time.sleep(.3)

    host.bus.register_object(path, node.interfaces[0], get_active, None, None)
    result = host.bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
        "org.freedesktop.DBus", "RequestName", GLib.Variant("(su)", (name, 4)),
        None, 0, 1000, None)
    assert result.unpack() == (1,)
    server = launch(args, host.env, "shield-server.log")
    ctx = GLib.MainContext.default()
    wait_for(lambda: ctx.iteration(False) and queried)
    gui = launch(args_client, client.env, "shield-client.log")
    wait_for(lambda: "display caps:" in (work/"shield-client.log").read_text())
    for _ in range(2):
        client.copy(b"viewer private")
        host.copy(b"desktop private")
        assert client.paste() == b"viewer private"
        client.click(640, 360)
        before = (work/"input.log").read_text().count("key v\n")
        client.chord(29, 47)
        assert host.paste() == b"desktop private"
        wait_for(lambda: (work/"input.log").read_text().count("key v\n") == before + 1)
        change(False)
        assert client.paste() == b"viewer private", "published the locked selection"
        host.copy(b"new selection")
        assert client.paste() == b"new selection"
        change(True)
    client.chord(29, 56, 42, 44)  # lose focus while locked
    change(False)
    host.copy(b"still private")
    assert client.paste() == b"new selection", "re-enabled sharing in view-only mode"
    client.chord(29, 56, 42, 16)
    assert gui.wait(timeout=4) == 0
    server.terminate()
    server.wait(timeout=6)
    print("screen shield at startup and during a mirror pauses clipboard, preserves keys")


def single_display():
    host, client = Desktop("host"), Desktop("client")
    (work/"host/tonari/config").write_text(f"[server]\nclients = {client.pin}\n")
    (work/"client/tonari/config").write_text(f"[peers]\n127.0.0.1 = {host.pin}\n")
    args = [binary, "-vv", "serve", "--allow-mirror", "--clipboard", "--listen", "127.0.0.1",
            "--port", port, "--allow", "127.0.0.1"]
    server = launch([*args, "--allow-position"], host.env, "server.log")
    wait_for(lambda: "listening on" in (work/"server.log").read_text())
    inactive_anchor(host, client)
    extension(host, client)
    launch([binary.parent/"examples/input-logger", work/"input.log"], host.env, "logger.log")
    wait_for(lambda: (work/"input.log").exists())
    host.copy(b"before sharing")
    outbound = "hello from client\n日本語".encode() * 2000
    client.copy(outbound)
    args_client = [binary, "-vv", "connect", "127.0.0.1", "--mirror", "--port", port,
                   "--clipboard", "--windowed"]
    gui = launch(args_client, client.env, "gui.log")
    wait_for(lambda: "display caps:" in (work/"gui.log").read_text())
    assert host.paste() == b"before sharing", "forwarded before paste"
    client.click(640, 360)
    client.chord(29, 42, 47)
    assert "key Control_L\nkey Shift_L\nkey V" in (work/"input.log").read_text()
    assert host.paste() == outbound, "local paste did not reach the host"
    print("Ctrl+Shift+V and multiblock text OK")
    for dy, flags in [(12., 4), (12., 4), (0., 5)]:  # two fingers, then lift
        client.call("NotifyPointerAxis", "(ddu)", (0., dy, flags))
    client.call("NotifyPointerAxisDiscrete", "(ui)", (0, 1))
    wait_for(lambda: {"scroll Smooth", "scroll Down"} <= set((work/"input.log").read_text().splitlines()))
    client.move(640, 14)  # title bar
    before = (work/"input.log").read_bytes()
    client.call("NotifyPointerAxis", "(ddu)", (0., 12., 4))
    time.sleep(.3)
    assert (work/"input.log").read_bytes() == before, "scrolled the host from the title bar"
    print("touchpad and wheel scrolling over the video OK")
    host.copy(b"new host selection")
    assert client.paste() == b"new host selection", "remote copy did not reach client"
    print("remote copy OK")
    png = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a8jkAAAAASUVORK5CYII=")
    client.copy(png, "image/png")
    client.click(640, 360)
    client.chord(29, 47)
    assert host.paste("image/png") == png
    host.copy(b"changed")
    host.copy(png, "image/png")
    assert client.paste("image/png") == png
    print("PNG OK in both directions")
    client.click(640, 360)
    client.chord(29, 48)
    client.move(640, 14)  # title bar
    client.chord(29, 46)
    client.move(640, 360)  # hover is not consent to capture keys
    client.chord(29, 32)
    keys = (work/"input.log").read_text().splitlines()
    assert "key b" in keys and "key c" not in keys and "key d" not in keys, keys
    print("keyboard capture ends on leaving video")
    for alt, side in [(56, "Alt_L"), (100, "Alt_R")]:
        client.move(640, 14)
        before = len((work/"input.log").read_text().splitlines())
        client.call("NotifyKeyboardKeycode", "(ub)", (alt, True))
        for _ in range(2):
            client.click(640, 360)
            client.chord(25)
            client.move(640, 14)
        client.click(640, 360)
        client.chord(25)
        client.call("NotifyKeyboardKeycode", "(ub)", (alt, False))
        client.chord(25)
        keys = (work/"input.log").read_text().splitlines()[before:]
        assert [k for k in keys if k.startswith("key ")] == [
            f"key {side}", "key Alt+p"] * 3 + ["key p"], keys
    print("Alt held before click and during re-entry, both sides and release OK")
    client.click(640, 360)
    client.chord(29, 56, 42, 51)
    client.chord(1)
    client.click(640, 360)
    client.chord(29, 30)
    assert "key a" in (work/"input.log").read_text()
    assert "key Escape" not in (work/"input.log").read_text()
    assert "key comma" not in (work/"input.log").read_text()
    print("settings shortcut and Escape stay local")
    client.chord(29, 56, 42, 44)  # view only
    before = (work/"input.log").read_bytes()
    host.copy(b"host private")
    assert client.paste("image/png") == png, "received clipboard in view-only mode"
    client.copy(b"client private")
    client.click(640, 360)
    client.chord(29, 47)
    client.chord(30)
    client.call("NotifyPointerAxis", "(ddu)", (0., 12., 4))
    assert host.paste() == b"host private", "pasted in view-only mode"
    assert (work/"input.log").read_bytes() == before, "input escaped view-only mode"
    client.chord(29, 56, 42, 44)
    client.chord(30)
    assert (work/"input.log").read_bytes() == before, "grabbed keys before click"
    client.click(640, 360)
    client.chord(30)
    assert (work/"input.log").read_text().count("key a\n") == 2
    print("view-only blocks keys, clicks and clipboard in both directions")
    sp.run([*args_client, "--view-only"], env=client.env, timeout=5, check=True)
    before = (work/"input.log").read_bytes()
    client.click(640, 360)
    client.chord(30)
    assert (work/"input.log").read_bytes() == before
    print("second invocation changed active session to view-only")
    server.terminate()
    server.wait(timeout=6)
    server = launch(args, host.env, "server.log")
    wait_for(lambda: (work/"gui.log").read_text().count("display caps:") >= 2)
    client.click(640, 360)
    client.chord(30)
    assert (work/"input.log").read_bytes() == before, "lost view-only on reconnect"
    client.chord(29, 56, 42, 16)
    assert gui.wait(timeout=4) == 0
    for log in ["gui.log", "server.log"]:
        assert "new host selection" not in (work/log).read_text()
    print("automatic reconnect and exit OK")
    # The restarted server permits mirrors, but has not opted into placement.
    primary, = host.monitors()
    gui = launch([binary, "connect", "127.0.0.1", "--port", port, "--position", "top",
                  "--size", "1280x720"], client.env, "denied.log")
    wait_for(lambda: "display caps:" in (work/"denied.log").read_text(), timeout=30)
    assert host.monitors()[primary] != (0, 720), "unexpected display placement"
    gui.terminate()
    assert gui.wait(timeout=6) == 0
    wait_for(lambda: len(host.monitors()) == 1)
    print("placement opt-out OK")
    client.copy(png, "image/png")
    off = [arg for arg in args_client if arg != "--clipboard"]
    gui = launch([*off, "--no-reconnect"], client.env, "off.log")
    wait_for(lambda: "display caps:" in (work/"off.log").read_text())
    host.copy(b"disabled")
    assert client.paste("image/png") == png, "clipboard sent when disabled"
    server.terminate()
    server.wait(timeout=6)
    time.sleep(1.5)
    assert (work/"off.log").read_text().count("link closed:") == 1
    client.chord(29, 56, 42, 16)
    assert gui.wait(timeout=4) == 0
    print("clipboard and retry opt-outs OK")
    screen_shield(host, client, args, args_client)


def file_transfers():
    from urllib.parse import unquote, urlsplit

    host, client = Desktop("host"), Desktop("client")
    for desktop in (host, client):
        base = work / desktop.role
        desktop.env.update(HOME=str(base), XDG_CACHE_HOME=str(base/".cache"))
        (base/"user-dirs.dirs").write_text('XDG_DOWNLOAD_DIR="$HOME/Downloads"\n')
    (work/"host/tonari/config").write_text(f"[server]\nclients = {client.pin}\nfiles = true\n")
    (work/"client/tonari/config").write_text(f"[peers]\n127.0.0.1 = {host.pin}\n")
    args = [binary, "-v", "serve", "--allow-mirror", "--clipboard", "--listen", "127.0.0.1",
            "--port", port, "--allow", "127.0.0.1"]
    server = launch(args, host.env, "server.log")
    wait_for(lambda: "listening on" in (work/"server.log").read_text())
    launch([binary.parent/"examples/input-logger", work/"input.log"], host.env, "logger.log")
    wait_for(lambda: (work/"input.log").exists())
    args_client = [binary, "-v", "connect", "127.0.0.1", "--mirror", "--port", port,
                   "--clipboard", "--windowed", "--no-grab"]
    gui = launch(args_client, client.env, "gui.log")
    wait_for(lambda: "display caps:" in (work/"gui.log").read_text(), timeout=30)
    client.click(640, 360)
    mime = "x-special/gnome-copied-files"
    files = [work/"大きな ファイル#1.bin", work/"empty"]
    files[0].write_bytes(os.urandom(16 * 1024 * 1024 + 17))
    files[1].touch()
    selection = "\n".join(f.as_uri() for f in files)
    def staged(desktop):
        return work/desktop.role/".cache/tonari/clipboard"

    def batches(desktop):
        return len(list(staged(desktop).glob("tonari-*")))

    def pasted(desktop, timeout=40):
        # What a paste gets. Asking is what sends the files.
        uris = desktop.paste("text/uri-list", timeout=timeout).decode().split()
        return [Path(unquote(urlsplit(uri).path)) for uri in uris]

    def verify(desktop):
        # Clipboard copies are staged in the cache, not in Downloads.
        dest = staged(desktop)
        assert not (work/desktop.role/"Downloads/tonari").exists()
        copies = pasted(desktop)
        assert len(copies) == len(files), copies
        for source, target in zip(files, copies):
            assert target.parent.parent == dest and target.name == source.name, target
            assert target.read_bytes() == source.read_bytes()
            assert int(target.stat().st_mtime) == int(source.stat().st_mtime)
        assert not list(dest.glob(".partial-*"))

    def press(x, y, button):
        client.move(x, y)
        for state in (True, False):
            client.call("NotifyPointerButton", "(ib)", (button, state))
            time.sleep(.08)
        time.sleep(.2)

    def recorder(name, *options, on=None):
        log = work/f"{name}.log"
        job = launch([binary.parent/"examples/input-logger", log, *options], (on or host).env,
                     f"{name}-window.log")
        wait_for(lambda: log.exists() and "ready" in log.read_text(), timeout=30)
        return job, log

    def pastes(log):
        return [line[7:].split("|") for line in log.read_text().splitlines()
                if line.startswith("pasted ")]

    # Ctrl+V offers the files; they cross once something on the host takes them.
    client.copy(("cut\n"+selection).encode(), mime)
    client.click(640, 360)
    client.chord(29, 47)
    wait_for(lambda: "key v" in (work/"input.log").read_text())
    time.sleep(1)
    assert not batches(host), "sent before anything pasted"
    verify(host)
    assert batches(host) == 1
    print("multi-file copy to host, sent when the host pastes, OK", flush=True)
    # A remote clipboard change alone must not offer anything.
    client.click(640, 360)
    host.copy(selection.encode(), "text/uri-list")
    client.chord(29, 46)
    host.copy(selection.encode(), "text/uri-list")
    time.sleep(1)
    assert not batches(client), "fetched before anything pasted"
    verify(client)
    print("multi-file copy to client, fetched when it pastes, OK", flush=True)

    # "Copy" in a menu on the host: the click that picks it asks for the files.
    client.click(640, 360)
    press(640, 300, 273)
    press(660, 320, 272)
    host.copy(selection.encode(), "text/uri-list")
    time.sleep(1.5)
    assert batches(client) == 1
    verify(client)
    assert batches(client) == 2
    # A cut in the same way moves nothing: a paste here gets a copy.
    note = work/"note.txt"
    note.write_text("note")
    client.click(640, 360)
    press(640, 300, 273)
    press(660, 320, 272)
    host.copy(f"cut\n{note.as_uri()}".encode(), mime)
    time.sleep(1)
    assert batches(client) == 2
    assert [c.read_text() for c in pasted(client)] == ["note"] and note.exists()
    print("menu copy and menu cut are offered without being sent OK", flush=True)

    # Once the host copies something else, what it offered before is gone.
    client.click(640, 360)
    client.chord(29, 46)
    host.copy(selection.encode(), "text/uri-list")
    time.sleep(.5)
    host.copy(b"newer text")
    assert client.paste() == b"newer text"
    client.click(640, 360)
    client.chord(29, 46)
    host.copy(selection.encode(), "text/uri-list")
    time.sleep(.5)
    host.copy(b"not shared", "x-kde-passwordManagerHint")
    time.sleep(.5)
    try:
        raise AssertionError(f"an older copy stayed: {client.paste('text/uri-list')}")
    except sp.CalledProcessError:
        pass
    print("a newer host copy removes what it offered before OK", flush=True)

    # A right-click paste on the host, folders and long selections.
    folder = work/"写真 フォルダー"
    (folder/"中/空").mkdir(parents=True)
    (folder/"中/a.txt").write_text("a")
    (folder/"link").symlink_to(files[0])
    many = work/"many"
    many.mkdir()
    for i in range(200):
        (many/f"{i:03}.txt").write_text(str(i))
    taker, taken = recorder("taker", "--paste")

    def check_folder(copy):
        assert copy.name == folder.name, copy
        assert (copy/"中/a.txt").read_text() == "a" and (copy/"中/空").is_dir()
        assert not (copy/"link").exists() and not (copy/"link").is_symlink()

    client.copy(folder.as_uri().encode(), "text/uri-list")
    client.click(640, 360)
    press(640, 360, 273)
    wait_for(lambda: pastes(taken), timeout=40)
    check_folder(Path(pastes(taken)[0][0]))
    print("right-click paste on the host takes a local folder OK", flush=True)
    sources = sorted(many.iterdir())
    client.copy("\n".join(f.as_uri() for f in sources).encode(), "text/uri-list")
    client.click(640, 360)
    client.chord(29, 47)
    wait_for(lambda: len(pastes(taken)) == 2, timeout=60)
    copies = [Path(c) for c in pastes(taken)[1]]
    assert [c.name for c in copies] == [f.name for f in sources]
    assert copies[199].read_text() == "199"
    print("200 files paste on the host OK", flush=True)
    client.click(640, 360)
    client.chord(29, 46)
    host.copy(folder.as_uri().encode(), "text/uri-list")
    time.sleep(1)
    copies = pasted(client)
    assert len(copies) == 1
    check_folder(copies[0])
    taker.terminate()
    taker.wait(timeout=6)
    print("a host folder pastes here without its links OK", flush=True)

    # A paste gets the files as they are now, and every way of copying counts.
    note = work/"changing.txt"
    note.write_text("first")
    client.click(640, 360)
    host.copy(note.as_uri().encode(), "text/uri-list")  # no key, no menu
    time.sleep(1)
    assert [c.read_text() for c in pasted(client)] == ["first"]
    note.write_text("second, longer")
    time.sleep(3.5)
    assert [c.read_text() for c in pasted(client)] == ["second, longer"]
    cut = f"cut\n{note.as_uri()}".encode()
    client.click(640, 360)
    client.chord(29, 45)
    host.copy(cut, mime)
    time.sleep(1)
    assert [c.read_text() for c in pasted(client)] == ["second, longer"]
    assert note.exists()
    print("a later paste gets the current file, and a cut can be taken OK", flush=True)

    # The host copies while this viewer is not looking. A paste there then gets
    # the host's copy, unless something was copied here in the meantime too.
    def look_away(local=None):
        away, keys = work/f"away-{time.time_ns()}.log", None
        job = launch([binary.parent/"examples/input-logger", away], client.env, "away-window.log")
        wait_for(lambda: away.exists() and "ready" in away.read_text(), timeout=30)
        time.sleep(.5)
        host.copy(b"copied on the host meanwhile")
        if local:
            client.copy(local.encode(), "text/plain;charset=utf-8")
        time.sleep(.5)
        job.terminate()
        job.wait(timeout=6)
        time.sleep(.5)
        client.click(640, 360)
        time.sleep(.5)
        client.chord(29, 47)
        time.sleep(1.5)
        return host.paste()

    client.copy(b"older local text", "text/plain;charset=utf-8")
    client.click(640, 360)
    time.sleep(.5)
    assert look_away() == b"copied on the host meanwhile"
    assert look_away("newer local text") == b"newer local text"
    print("a copy made on the host while away is kept OK", flush=True)

    # Nothing is sent for a large file until it is pasted.
    big = work/"big.bin"
    with big.open("wb") as output:
        output.truncate(128 * 1024 * 1024)
    before = batches(client)
    client.click(640, 360)
    client.chord(29, 46)
    host.copy(big.as_uri().encode(), "text/uri-list")
    time.sleep(2)
    assert batches(client) == before and not list(staged(client).glob(".partial-*"))
    copies = pasted(client, timeout=90)
    assert copies[0].name == big.name and copies[0].stat().st_size == big.stat().st_size
    print("a large file is fetched only when pasted OK", flush=True)

    # A second paste made while the first is still arriving is served next.
    first, second = work/"first.bin", work/"second.txt"
    with first.open("wb") as output:
        output.truncate(512 * 1024 * 1024)
    second.write_text("second")
    host.copy(first.as_uri().encode(), "text/uri-list")
    time.sleep(1)
    early = launch(["sh", "-c", 'exec wl-paste -n --type text/uri-list > "$1"', "sh",
                    work/"early.uris"], client.env, "early-paste.log")
    wait_for(lambda: list(staged(client).glob(".partial-*")), timeout=30)
    host.copy(second.as_uri().encode(), "text/uri-list")
    time.sleep(.5)
    assert [c.read_text() for c in pasted(client, timeout=120)] == ["second"]
    early.wait(timeout=60)
    assert (work/"early.uris").read_text().split()[0].endswith("first.bin")
    print("pastes made during a transfer are served in turn OK", flush=True)

    # Cancelling the transfer on screen keeps what was asked for behind it.
    slow, after = work/"slow.bin", work/"after.txt"
    with slow.open("wb") as output:
        output.truncate(1024 * 1024 * 1024)
    after.write_text("after")

    def paste_later(name):
        return launch(["sh", "-c", 'exec wl-paste -n --type text/uri-list > "$1"', "sh",
                       work/f"{name}.uris"], client.env, f"{name}-paste.log")

    client.click(640, 360)
    time.sleep(.5)
    host.copy(slow.as_uri().encode(), "text/uri-list")
    time.sleep(1)
    dropped = paste_later("slow")
    wait_for(lambda: list(staged(client).glob(".partial-*")), timeout=30)
    host.copy(after.as_uri().encode(), "text/uri-list")
    time.sleep(.5)
    waiting = paste_later("after")
    time.sleep(.5)
    # Where the panel sits depends on the window: come at its button from below.
    for y in range(704, 560, -12):
        client.click(640, y)
        time.sleep(.2)
        if dropped.poll() is not None:
            break
    dropped.wait(timeout=30)
    waiting.wait(timeout=60)
    got = (work/"after.uris").read_text().split()
    assert Path(unquote(urlsplit(got[0]).path)).read_text() == "after"
    assert not (work/"slow.uris").read_text()
    assert not list(staged(client).glob("tonari-*/slow.bin"))
    print("cancelling a transfer keeps what waits behind it OK", flush=True)

    # A paste the viewer will not serve is answered, so that later ones work.
    refused = work/"refused.txt"
    refused.write_text("refused")
    taker, keys = recorder("refused")
    client.copy(refused.as_uri().encode(), "text/uri-list")
    client.click(640, 360)
    client.chord(29, 47)
    wait_for(lambda: "key v" in keys.read_text())
    time.sleep(1)
    client.chord(29, 56, 42, 44)  # view only
    time.sleep(1)
    before, asked = batches(host), time.monotonic()
    try:
        got = host.paste("text/uri-list", timeout=10)
    except sp.CalledProcessError:
        got = b""
    assert got == b"" and time.monotonic() - asked < 8 and batches(host) == before
    client.chord(29, 56, 42, 44)
    time.sleep(1)
    client.click(640, 360)
    client.chord(29, 47)
    time.sleep(1)
    assert [c.read_text() for c in pasted(host)] == ["refused"]
    taker.terminate()
    taker.wait(timeout=6)
    print("nothing crosses in view-only, and later pastes work OK", flush=True)
    client.click(640, 360)
    client.chord(29, 46)
    host.copy(selection.encode(), "text/uri-list")
    time.sleep(2)
    # Keep the first viewer and its received files visible, then launch a
    # second paired host on another loopback address. Use real Wayland DnD.
    client.chord(125, 105)
    other = Desktop("other")
    other.env.update(HOME=str(work/"other"))
    (work/"other/user-dirs.dirs").write_text('XDG_DOWNLOAD_DIR="$HOME/Downloads"\n')
    (work/"other/tonari/config").write_text(f"[server]\nclients = {client.pin}\nfiles = true\n")
    with (work/"client/tonari/config").open("a") as conf:
        conf.write(f"127.0.0.2 = {other.pin}\n")
    other_args = args.copy()
    other_args[other_args.index("--listen") + 1] = "127.0.0.2"
    launch(other_args, other.env, "other-server.log")
    wait_for(lambda: "listening on" in (work/"other-server.log").read_text(), timeout=30)
    gui2 = launch([a if a != "127.0.0.1" else "127.0.0.2" for a in args_client],
                  dict(client.env, WAYLAND_DEBUG="client"), "gui2.log")
    wait_for(lambda: "display caps:" in (work/"gui2.log").read_text(), timeout=30)
    # Per-host application ids must not leak into the window's app id, or the
    # desktop entry no longer provides its name and icon.
    app_ids = [l for l in (work/"gui2.log").read_text().splitlines() if "set_app_id" in l]
    assert app_ids and app_ids[-1].endswith('set_app_id("io.github.hjosugi.tonari")'), app_ids
    client.chord(125, 106)

    def drag_to(x):
        client.move(475, 17)  # what the host copied, in the title bar
        client.call("NotifyPointerButton", "(ib)", (272, True))
        for _ in range(25):
            client.call("NotifyPointerMotionRelative", "(dd)", ((x-475)/25, 14.))
            time.sleep(.03)
        client.call("NotifyPointerButton", "(ib)", (272, False))
        time.sleep(.4)

    drag_to(305)  # must not bounce a selection back to its source
    assert not (work/"host/Downloads/tonari").exists()
    drag_to(950)
    dest = work/"other/Downloads/tonari"
    wait_for(lambda: all((dest/source.name).exists() for source in files), timeout=40)
    for source in files:
        assert (dest/source.name).read_bytes() == source.read_bytes()
    print("drag from one remote host to another OK", flush=True)
    # The same names again are numbered, never overwritten.
    drag_to(950)
    again_names = ["大きな ファイル#1 (2).bin", "empty (2)"]
    wait_for(lambda: all((dest/n).exists() for n in again_names), timeout=40)
    assert sorted(p.name for p in dest.iterdir()) == sorted([f.name for f in files] + again_names)
    print("dropped files are numbered in one folder OK", flush=True)
    # A file copied on one host pastes on the other, and nothing is fetched or
    # sent before that paste.
    note = work/"between.txt"
    note.write_text("between")
    taker, taken = recorder("between", "--paste", on=other)
    before = batches(client)
    client.click(320, 360)
    client.chord(29, 46)
    host.copy(note.as_uri().encode(), "text/uri-list")
    time.sleep(1.5)
    assert batches(client) == before
    client.click(960, 360)
    client.chord(29, 47)
    wait_for(lambda: pastes(taken), timeout=40)
    assert Path(pastes(taken)[0][0]).read_text() == "between"
    assert batches(client) == before + 1
    print("copy on one host and paste on the other OK", flush=True)
    taker.terminate()
    taker.wait(timeout=6)
    gui2.terminate()
    gui2.wait(timeout=6)

    def drag(dx):
        log = work/"input.log"
        before = len(log.read_text().splitlines())
        client.move(200, 360)
        client.call("NotifyPointerButton", "(ib)", (272, True))
        time.sleep(.2)
        for _ in range(20):
            client.call("NotifyPointerMotionRelative", "(dd)", (dx/20, 0.))
            time.sleep(.03)
        time.sleep(.3)
        client.call("NotifyPointerButton", "(ib)", (272, False))
        time.sleep(.6)
        new = log.read_text().splitlines()[before:]
        return [next(l.split(" at ")[1] for l in new if l.startswith(kind+" 1 at"))
                for kind in ("button", "release")]

    client.click(320, 360)
    pressed, released = drag(250)  # stays over the video
    assert pressed != released, (pressed, released)
    pressed, released = drag(700)  # out over the other half of the screen
    assert pressed == released, ("dropped on the host", pressed, released)
    print("a drag pulled out of the window is called off OK", flush=True)
    client.click(320,360)
    client.chord(29, 56, 42, 44)
    sent = batches(host)
    client.copy(selection.encode(), "text/uri-list")
    client.click(320, 360)
    client.chord(29, 47)
    time.sleep(1)
    assert batches(host) == sent
    assert files[0].name not in (work/"server.log").read_text()+(work/"gui.log").read_text()
    print("file sharing disabled in view-only OK", flush=True)

    # Kill the sender before commit. The receiver must release the temporary
    # directory, leave the previous batch alone, and accept a fresh retry.
    client.chord(29, 56, 42, 44)
    large = work/"interrupt.bin"
    with large.open("wb") as output:
        output.truncate(256 * 1024 * 1024)
    client.copy(large.as_uri().encode(), "text/uri-list")
    client.click(320, 360)
    client.chord(29, 47)
    saved = staged(host)
    launch(["wl-paste", "--type", "text/uri-list"], host.env, "waiting-paste.log")
    wait_for(lambda: any(saved.glob(".partial-*")))
    gui.kill()
    gui.wait(timeout=5)
    wait_for(lambda: not any(saved.glob(".partial-*")))
    assert batches(host) == sent
    gui = launch(args_client, client.env, "retry.log")
    wait_for(lambda: "display caps:" in (work/"retry.log").read_text(), timeout=30)
    client.copy(selection.encode(), "text/uri-list")
    client.click(640, 360)
    client.chord(29, 47)
    pasted(host)
    assert batches(host) == sent + 1
    newest = max(saved.glob("tonari-*"), key=lambda p: p.stat().st_ctime_ns)
    assert (newest/files[0].name).read_bytes() == files[0].read_bytes()
    print("interruption, cleanup and retry without overwrite OK", flush=True)
    # Cut on the host, then paste there: the host keeps its own clipboard and
    # nothing older from the client is sent over it.
    note = work/"host-only.txt"
    note.write_text("host")
    cut = f"cut\n{note.as_uri()}".encode()
    again = work/"again.txt"
    again.write_text("again")
    # A window on the host that records the keys it is given.
    taker, keys = recorder("newer")
    client.click(640, 360)
    before = batches(host)
    host.copy(cut, mime)
    client.chord(29, 47)
    wait_for(lambda: "key v" in keys.read_text())
    assert host.paste(mime) == cut and batches(host) == before
    taker.terminate()
    taker.wait(timeout=6)
    print("a newer host copy is not replaced on paste OK", flush=True)
    # A newer local copy wins again. Pasting it twice sends it only once,
    # also after the window lost and regained focus.
    client.copy(again.as_uri().encode(), "text/uri-list")
    client.click(640, 360)
    def host_has_again():
        try:
            return b"again.txt" in host.paste("text/uri-list")
        except sp.CalledProcessError:
            return False

    client.chord(29, 47)
    wait_for(host_has_again)  # asking is what sends it
    assert batches(host) == before + 1
    client.chord(29, 47)
    time.sleep(1)
    assert batches(host) == before + 1
    ready = work/"elsewhere.log"
    elsewhere = launch([binary.parent/"examples/input-logger", ready], client.env, "elsewhere-window.log")
    wait_for(lambda: ready.exists() and "ready" in ready.read_text(), timeout=30)
    time.sleep(1)
    elsewhere.terminate()
    elsewhere.wait(timeout=6)
    time.sleep(1)
    client.click(640, 360)
    client.chord(29, 47)
    wait_for(host_has_again)
    assert batches(host) == before + 1
    print("repeated paste without sending again OK", flush=True)
    # The panel appears under the resting pointer. That is not leaving the
    # video: the paste happens and typing still reaches the host.
    under = work/"under.bin"
    under.write_bytes(os.urandom(48 * 1024 * 1024))
    taker, keys = recorder("under", "--paste")
    client.copy(under.as_uri().encode(), "text/uri-list")
    client.click(640, 360)
    client.click(640, 630)
    client.chord(29, 47)
    wait_for(lambda: pastes(keys), timeout=60)
    client.chord(30)
    wait_for(lambda: "key a" in keys.read_text())
    taker.terminate()
    taker.wait(timeout=6)
    print("a panel under the pointer keeps the keyboard on the host OK", flush=True)
    gui.terminate()
    server.terminate()


try:
    if os.getenv("TONARI_FILES_E2E") == "1":
        file_transfers()
    elif os.getenv("TONARI_EDGE_E2E") == "1":
        edge_switching()
    else:
        if os.getenv("TONARI_MULTI_ONLY") != "1":
            single_display()
        multi_display()
finally:
    # dbus-run-session does not stop the compositor and the services it started.
    for job in reversed(jobs):
        if job.poll() is None:
            os.killpg(job.pid, signal.SIGTERM)
            try:
                job.wait(timeout=3)
            except sp.TimeoutExpired:
                os.killpg(job.pid, signal.SIGKILL)
                job.wait()
