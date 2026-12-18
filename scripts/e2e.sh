#!/usr/bin/env bash
# End-to-end test against a nested, headless mutter on its own D-Bus session,
# so the desktop you are sitting at is not touched.
#
#   scripts/e2e.sh [path/to/tonari]
#
# Needs mutter and a VA-API capable GPU. Build first:
#   cargo build --release --bins --examples
set -euo pipefail

TONARI=$(realpath "${1:-${CARGO_TARGET_DIR:-target}/release/tonari}")
LOGGER=${TONARI_E2E_LOGGER:-$(dirname "$TONARI")/examples/input-logger}
PORT=${TONARI_E2E_PORT:-7391}
# shellcheck disable=SC2046 # one word per job
trap 'kill $(jobs -p) 2>/dev/null; wait 2>/dev/null' EXIT

if [ -z "${TONARI_E2E_INNER:-}" ]; then
    WORK=$(mktemp -d "${TMPDIR:-/tmp}/tonari-e2e.XXXXXX")
    export TONARI_E2E_INNER=1 TONARI_E2E_WORK=$WORK
    exec dbus-run-session -- "$0" "$TONARI"
fi
WORK=$TONARI_E2E_WORK
echo "work dir: $WORK"

# Keep the nested session away from the real one.
unset DISPLAY
export WAYLAND_DISPLAY=tonari-e2e-$$ GTK_A11Y=none
mutter --headless --wayland --no-x11 --wayland-display="$WAYLAND_DISPLAY" >"$WORK/mutter.log" 2>&1 &
for _ in $(seq 50); do
    gdbus introspect --session --dest org.gnome.Mutter.RemoteDesktop --object-path /org/gnome/Mutter/RemoteDesktop >/dev/null 2>&1 && break
    sleep 0.1
done

# Generate two independent identities and pin them before any connections.
export XDG_CONFIG_HOME="$WORK/client" XDG_STATE_HOME="$WORK/state"
client_pin=$("$TONARI" identity)
server_pin=$(XDG_CONFIG_HOME="$WORK/server" "$TONARI" identity)
printf '[peers]\n127.0.0.1 = %s\n' "$server_pin" > "$WORK/client/tonari/config"
printf '[server]\naudit = file\nclients = %s\n' "$client_pin" > "$WORK/server/tonari/config"

XDG_CONFIG_HOME="$WORK/server" GST_DEBUG=${TONARI_E2E_GST_DEBUG:-1} "$TONARI" -vv serve --listen 127.0.0.1 --allow 127.0.0.1 --port "$PORT" --grace 30 >"$WORK/server.log" 2>&1 &
sleep 0.5

echo "== reject an unpaired client before creating a monitor"
mkdir -p "$WORK/stranger/tonari"
cp "$WORK/client/tonari/config" "$WORK/stranger/tonari/config"
if XDG_CONFIG_HOME="$WORK/stranger" "$TONARI" probe 127.0.0.1 --port "$PORT" --seconds 3 >"$WORK/stranger.log" 2>&1; then
    echo "FAIL: unpaired client accepted"; exit 1
fi
grep -q 'TLS handshake failed' "$WORK/server.log" || { echo "FAIL: no TLS rejection"; exit 1; }
[ ! -s "$WORK/state/tonari/audit.jsonl" ] || { echo "FAIL: unpaired session"; exit 1; }

echo "== 1. video: create the monitor and keep it"
"$TONARI" probe 127.0.0.1 --port "$PORT" --size 1280x720 --seconds 3 --keep

echo "== GTK client on the nested display"
GDK_BACKEND=wayland "$TONARI" -v connect 127.0.0.1 --port "$PORT" --size 1280x720 --windowed --no-grab >"$WORK/gtk.log" 2>&1 &
GTK_PID=$!
for _ in $(seq 100); do grep -q 'display caps:' "$WORK/gtk.log" && break; sleep 0.1; done
kill "$GTK_PID" 2>/dev/null || true
wait "$GTK_PID"
grep -q 'display caps:' "$WORK/gtk.log" || { echo "FAIL: GTK received no frame"; exit 1; }

echo "== 2. a window on the virtual monitor"
GDK_BACKEND=wayland "$LOGGER" "$WORK/input.log" >"$WORK/logger.out" 2>&1 &
LOGGER_PID=$!
for _ in $(seq 50); do grep -q ready "$WORK/input.log" 2>/dev/null && break; sleep 0.1; done
sleep "${TONARI_E2E_SETTLE:-1}"

echo "== 3. reconnect, send input, save a frame"
"$TONARI" probe 127.0.0.1 --port "$PORT" --size 1280x720 --seconds 3 --keep --input-test --snapshot "$WORK/frame.png"
sleep 0.5
kill "$LOGGER_PID" 2>/dev/null || true

echo "== 4. latency: an app that paints the clock on every frame"
GDK_BACKEND=wayland "$LOGGER" "$WORK/clock.log" --clock >"$WORK/clock.out" 2>&1 &
for _ in $(seq 50); do grep -q ready "$WORK/clock.log" 2>/dev/null && break; sleep 0.1; done
sleep 1
"$TONARI" probe 127.0.0.1 --port "$PORT" --size 1280x720 --seconds "${TONARI_E2E_SECONDS:-5}" --latency | tee "$WORK/latency.txt"
sleep 0.5

echo "== input seen by the window"
cat "$WORK/input.log"
fail=0
grep -q "button 1" "$WORK/input.log" || { echo "FAIL: no click"; fail=1; }
for k in t o n a r i Return; do
    grep -qx "key $k" "$WORK/input.log" || { echo "FAIL: key $k missing"; fail=1; }
done
grep -q "scroll" "$WORK/input.log" || { echo "FAIL: no scroll"; fail=1; }
[ -s "$WORK/frame.png" ] || { echo "FAIL: no frame saved"; fail=1; }
if ! grep -q "^latency (" "$WORK/latency.txt"; then echo "FAIL: no latency samples"; fail=1; fi
grep -q "removing the virtual monitor" "$WORK/server.log" || { echo "FAIL: monitor not removed after goodbye"; fail=1; }
audit="$WORK/state/tonari/audit.jsonl"
for event in connect disconnect monitor_create monitor_remove; do
    grep -Fq "\"event\":\"$event\"" "$audit" || { echo "FAIL: missing $event"; fail=1; }
done
grep -Eq '"input_count":[1-9]' "$audit" || { echo "FAIL: no input count"; fail=1; }
if grep -Eq 'Key \{|Motion \{|"k":|"x":' "$WORK/server.log" "$audit"; then
    echo "FAIL: input contents leaked"; fail=1
fi
if [ $fail = 0 ]; then echo "e2e: ok"; else echo "e2e: FAILED (logs in $WORK)"; fi
exit $fail
