#!/usr/bin/env bash
# End-to-end test against a nested, headless mutter on its own D-Bus session,
# so the desktop you are sitting at is not touched.
#
#   scripts/e2e.sh [path/to/tonari]
#
#   TONARI_E2E_SIZE=1920x1080 TONARI_E2E_REFRESH=90 TONARI_E2E_BITRATE=10000 scripts/e2e.sh
#   TONARI_E2E_MIRROR=1 scripts/e2e.sh   # share an existing 1080p output at 720p
#   TONARI_E2E_CLOCK_SKEW=1 scripts/e2e.sh  # client uptime two days ahead (Linux time namespace)
#   TONARI_E2E_SLEEP=1 scripts/e2e.sh    # require a working logind sleep inhibitor
#   TONARI_E2E_SLEEP=0 scripts/e2e.sh    # verify the server opt-out
#   TONARI_E2E_SLEEP=fail scripts/e2e.sh # simulate an unavailable system bus
#   TONARI_E2E_FEC=1 TONARI_E2E_DROP_EVERY=100 scripts/e2e.sh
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
outputs=()
server_args=()
client_args=()
if [[ ${TONARI_E2E_MIRROR:-0} == 1 ]]; then
    outputs=(--virtual-monitor 1920x1080)
    server_args=(--allow-mirror)
    # The mirror coordinate assertions use a fixed viewport.
    client_args=(--mirror --size 1280x720)
else
    client_args=(--size "${TONARI_E2E_SIZE:-1280x720}" --refresh "${TONARI_E2E_REFRESH:-60}")
fi
if [[ -n ${TONARI_E2E_BITRATE:-} ]]; then
    server_args+=(--bitrate "$TONARI_E2E_BITRATE")
fi
if [[ ${TONARI_E2E_FEC:-0} == 1 ]]; then
    server_args+=(--fec)
    # With VBR the clock often fits in a single RTP packet, for which the
    # encoder skips parity. Exercise multi-packet frames in the FEC loss test.
    if [[ -n ${TONARI_E2E_DROP_EVERY:-} ]]; then
        server_args+=(--rate-control cbr)
    fi
fi
if [[ ${TONARI_E2E_SLEEP:-} == 0 ]]; then
    server_args+=(--allow-sleep)
fi
mutter "${outputs[@]}" --headless --wayland --no-x11 --wayland-display="$WAYLAND_DISPLAY" >"$WORK/mutter.log" 2>&1 &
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

(
    if [[ ${TONARI_E2E_SLEEP:-} == fail ]]; then
        export DBUS_SYSTEM_BUS_ADDRESS="unix:path=$WORK/no-system-bus"
    fi
    export XDG_CONFIG_HOME="$WORK/server" GST_DEBUG=${TONARI_E2E_GST_DEBUG:-1}
    exec "$TONARI" -vv serve "${server_args[@]}" --listen 127.0.0.1 --allow 127.0.0.1 --port "$PORT" --grace 30
) >"$WORK/server.log" 2>&1 &
sleep 0.5

echo "== reject an unpaired client before creating a monitor"
mkdir -p "$WORK/stranger/tonari"
cp "$WORK/client/tonari/config" "$WORK/stranger/tonari/config"
if XDG_CONFIG_HOME="$WORK/stranger" "$TONARI" probe 127.0.0.1 "${client_args[@]}" --port "$PORT" --seconds 3 >"$WORK/stranger.log" 2>&1; then
    echo "FAIL: unpaired client accepted"; exit 1
fi
grep -q 'TLS handshake failed' "$WORK/server.log" || { echo "FAIL: no TLS rejection"; exit 1; }
[ ! -s "$WORK/state/tonari/audit.jsonl" ] || { echo "FAIL: unpaired session"; exit 1; }

if ((${#outputs[@]})); then
    gdctl show >"$WORK/before"
else
    if "$TONARI" probe 127.0.0.1 --mirror --port "$PORT" --seconds 2 >"$WORK/denied.log" 2>&1; then
        echo "FAIL: mirror without consent"; exit 1
    fi
    grep -q "mirror unavailable" "$WORK/denied.log"
    [ ! -s "$WORK/state/tonari/audit.jsonl" ] || { echo "FAIL: unexpected session"; exit 1; }
fi
echo "== 1. video"
"$TONARI" probe 127.0.0.1 "${client_args[@]}" --port "$PORT" --seconds 3 --keep

echo "== GTK client on the nested display"
GDK_BACKEND=wayland "$TONARI" -v connect 127.0.0.1 "${client_args[@]}" --port "$PORT" --windowed --no-grab >"$WORK/gtk.log" 2>&1 &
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
"$TONARI" probe 127.0.0.1 "${client_args[@]}" --port "$PORT" --seconds 3 --keep --input-test --snapshot "$WORK/frame.png"
sleep 0.5
kill "$LOGGER_PID" 2>/dev/null || true

echo "== 4. latency: an app that paints the clock on every frame"
GDK_BACKEND=wayland "$LOGGER" "$WORK/clock.log" --clock >"$WORK/clock.out" 2>&1 &
for _ in $(seq 50); do grep -q ready "$WORK/clock.log" 2>/dev/null && break; sleep 0.1; done
sleep 1
if [[ -n ${TONARI_E2E_DROP_EVERY:-} ]]; then
    client_args+=(--drop-every "$TONARI_E2E_DROP_EVERY")
fi
clock_env=()
if [[ ${TONARI_E2E_CLOCK_SKEW:-0} == 1 ]]; then
    clock_env=(unshare --user --map-current-user --time --monotonic 172800 --fork)
fi
"${clock_env[@]}" "$TONARI" probe 127.0.0.1 "${client_args[@]}" --port "$PORT" --seconds "${TONARI_E2E_SECONDS:-5}" --latency | tee "$WORK/latency.txt"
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
grep -q '^clock: server minus client ' "$WORK/latency.txt" || { echo "FAIL: no clock sync"; fail=1; }
grep -Eq '^clock frames: [1-9][0-9]* unique,' "$WORK/latency.txt" || { echo "FAIL: no draw numbers"; fail=1; }
if ((${#clock_env[@]})); then
    # Allow half the measured round trip and rounding of printed times.
    awk '/^clock: server minus client / {
        delta = $5 + 172800000
        bound = $9 / 2 + 0.002
        ok = delta >= -bound && delta <= bound
    } END {exit !ok}' "$WORK/latency.txt" || { echo "FAIL: client clock offset"; fail=1; }
fi
if [[ ${TONARI_E2E_FEC:-0} == 1 ]]; then
    grep -qx "video FEC: on" "$WORK/latency.txt" || { echo "FAIL: no FEC negotiation"; fail=1; }
    if [[ -n ${TONARI_E2E_DROP_EVERY:-} ]]; then
        grep -Eq "[(][1-9][0-9]* via FEC" "$WORK/latency.txt" || { echo "FAIL: no FEC recovery"; fail=1; }
    fi
fi
audit="$WORK/state/tonari/audit.jsonl"
case ${TONARI_E2E_SLEEP:-} in
    1) mode=on ;;
    0) mode=off ;;
    fail) mode=fail ;;
    "") mode= ;;
    *) echo "invalid TONARI_E2E_SLEEP"; exit 2 ;;
esac
if [[ -n $mode ]]; then
    awk -v mode="$mode" -f "$(dirname "$0")/check-sleep.awk" "$audit" ||
        { echo "FAIL: unexpected sleep events"; fail=1; }
fi
events=(monitor_create monitor_remove)
if ((${#outputs[@]})); then
    events=(mirror_start mirror_stop)
    gdctl show >"$WORK/after"
    cmp "$WORK/before" "$WORK/after"
    grep -q '^button 1 at 960,540$' "$WORK/input.log" || { echo "FAIL: mirror input scaling"; fail=1; }
    grep -q '1280x720' "$WORK/latency.txt" || { echo "FAIL: mirror downscaling"; fail=1; }
    if grep -q 'monitor_create' "$audit"; then echo "FAIL: unexpected virtual monitor"; fail=1; fi
else
    grep -q "removing the virtual monitor" "$WORK/server.log" || { echo "FAIL: monitor not removed after goodbye"; fail=1; }
fi
for event in connect disconnect "${events[@]}"; do
    grep -Fq "\"event\":\"$event\"" "$audit" || { echo "FAIL: missing $event"; fail=1; }
done
grep -Eq '"input_count":[1-9]' "$audit" || { echo "FAIL: no input count"; fail=1; }
if grep -Eq 'Key \{|Motion \{|"k":|"x":' "$WORK/server.log" "$audit"; then
    echo "FAIL: input contents leaked"; fail=1
fi
if ((${#outputs[@]})); then
    echo "== switch a running GTK client from extended to mirror and back"
    connect=(connect 127.0.0.1 --port "$PORT" --size 1280x720 --windowed --no-grab)
    GDK_BACKEND=wayland "$TONARI" "${connect[@]}" >"$WORK/switch.log" 2>&1 &
    GTK_PID=$!
    for count in 1 2 3; do
        for _ in $(seq 100); do
            if [[ $(grep -c 'display caps:' "$WORK/switch.log") -ge $count ]]; then break; fi
            sleep 0.1
        done
        [[ $(grep -c 'display caps:' "$WORK/switch.log") -ge $count ]] || { echo "FAIL: switch $count"; exit 1; }
        case $count in
          1) GDK_BACKEND=wayland "$TONARI" "${connect[@]}" --mirror ;;
          2) GDK_BACKEND=wayland "$TONARI" "${connect[@]}" --extend ;;
        esac
    done
    kill "$GTK_PID"
    wait "$GTK_PID"
    [[ $(grep -c 'mirroring the primary monitor' "$WORK/switch.log") == 1 ]]
    [[ $(grep -c 'monitor_create' "$audit") == 2 ]]
fi
if [ $fail = 0 ]; then echo "e2e: ok"; else echo "e2e: FAILED (logs in $WORK)"; fi
exit $fail
