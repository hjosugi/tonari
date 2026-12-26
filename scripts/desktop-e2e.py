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
port = "7392"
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
    def __init__(self, role):
        self.role = role
        self.env = dict(os.environ, WAYLAND_DISPLAY=f"tonari-{os.getpid()}-{role}",
                        GTK_A11Y="none", GDK_BACKEND="wayland", GSETTINGS_BACKEND="memory", XDG_STATE_HOME=str(work/role),
                        XDG_CONFIG_HOME=str(work/role))
        for name in ["DISPLAY", "DBUS_SESSION_BUS_ADDRESS", "WAYLAND_SOCKET"]:
            self.env.pop(name, None)
        m = launch(["dbus-run-session", "--", "sh", "-c",
                    'echo "$DBUS_SESSION_BUS_ADDRESS"; exec mutter --headless --wayland '
                    '--no-x11 --virtual-monitor 1280x720 --wayland-display="$WAYLAND_DISPLAY"'],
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

    def paste(self, mime="text/plain;charset=utf-8"):
        return sp.check_output(["wl-paste", "-n", "--type", mime], env=self.env, timeout=4)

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


try:
    host, client = Desktop("host"), Desktop("client")
    (work/"host/tonari/config").write_text(f"[server]\nclients = {client.pin}\n")
    (work/"client/tonari/config").write_text(f"[peers]\n127.0.0.1 = {host.pin}\n")
    args = [binary, "-vv", "serve", "--allow-mirror", "--clipboard", "--listen", "127.0.0.1",
            "--port", port, "--allow", "127.0.0.1"]
    server = launch([*args, "--allow-position"], host.env, "server.log")
    wait_for(lambda: "listening on" in (work/"server.log").read_text())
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
