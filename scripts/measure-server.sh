#!/usr/bin/env bash
# Serve a single benchmark on a private desktop, using the existing pairing.
#   scripts/measure-server.sh "$(tailscale ip -4)" [port] [path/to/tonari]
set -euo pipefail
listen=${1:?supply the server address to bind, e.g. the output of tailscale ip -4}
port=${2:-7391}
binary=$(realpath "${3:-${CARGO_TARGET_DIR:-target}/release/tonari}")
logger=$(dirname "$binary")/examples/input-logger
if [[ ! -x $binary || ! -x $logger ]]; then
    echo 'Build tonari and input-logger with cargo build --release --locked --bins --examples' >&2
    exit 1
fi

# Never use the login session's display or send test input to it.
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET
export WAYLAND_DISPLAY=tonari-measure-$$ GDK_BACKEND=wayland GTK_A11Y=none GSETTINGS_BACKEND=memory
# The clock needs neither the login session’s file mounts nor desktop portals.
export GIO_USE_VFS=local GDK_DEBUG=no-portals
exec dbus-run-session -- bash -euo pipefail -s -- "$binary" "$logger" "$listen" "$port" <<'SESSION'
work=$(mktemp -d)
cleanup() {
    jobs -p | xargs -r kill 2>/dev/null || true
    wait || true
    rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
mutter --headless --wayland --no-x11 --wayland-display="$WAYLAND_DISPLAY" >"$work/mutter.log" 2>&1 &
gdbus wait --session --timeout 10 org.gnome.Mutter.RemoteDesktop || { cat "$work/mutter.log"; exit 1; }
RUST_LOG=tonari=info "$1" -v serve --listen "$3" --port "$4" --grace 0 --max-clients 1 --allow-sleep >"$work/server.log" 2>&1 &
server=$!
wait_for() {
    local deadline=$((SECONDS + $2))
    until grep -q "$1" "$work/server.log"; do
        if ! kill -0 "$server" 2>/dev/null || ((SECONDS >= deadline)); then
            echo "Server stopped or timed out waiting for '$1'." >&2
            tail -n 5 "$work/server.log" >&2
            exit 1
        fi
        sleep 0.1
    done
}
wait_for 'listening on' 10
echo "Ready on $3 port $4. Start the paired client's probe --latency within two minutes."
# The new virtual monitor is the only output in this compositor.
wait_for 'video flowing' 120
"$2" /dev/null --clock &
clock=$!
until grep -q 'removing the virtual monitor' "$work/server.log"; do
    if ! kill -0 "$server" 2>/dev/null || ! kill -0 "$clock" 2>/dev/null; then exit 1; fi
    sleep 0.2
done
echo 'Probe disconnected.'
SESSION
