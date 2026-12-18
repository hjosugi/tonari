#!/bin/sh
# Remove tonari for the current user. Leave unrelated files and OS packages alone.
set -eu
case "${1:-}" in
    ""|--keep-data) ;;
    *) echo "usage: uninstall.sh [--keep-data]" >&2; exit 2 ;;
esac
if [ "$#" -gt 1 ]; then echo "usage: uninstall.sh [--keep-data]" >&2; exit 2; fi

bin=${TONARI_BIN_DIR:-$HOME/.local/bin}/tonari
config=${XDG_CONFIG_HOME:-$HOME/.config}
data=${XDG_DATA_HOME:-$HOME/.local/share}
state=${XDG_STATE_HOME:-$HOME/.local/state}
unit=$config/systemd/user/tonari.service
entry=$data/applications/io.github.hjosugi.tonari.desktop

for dir in "$config" "$data" "$state" "${bin%/*}"; do
    case "$dir" in /*) ;; *) echo "expected absolute path: $dir" >&2; exit 1 ;; esac
done
# Check both launchers before stopping or removing anything. Avoid touching
# a second installation or a hand-written service with the same name.
if [ -e "$unit" ] && ! grep -Fxq "ExecStart=$bin serve" "$unit"; then
    echo "different service in $unit, check TONARI_BIN_DIR" >&2; exit 1
fi
if [ -e "$entry" ] && ! grep -Fxq "Exec=$bin connect" "$entry"; then
    echo "different desktop entry in $entry, check TONARI_BIN_DIR" >&2; exit 1
fi
if [ -e "$unit" ]; then
    systemctl --user disable --now tonari.service
    rm -f -- "$unit"
    systemctl --user daemon-reload
fi
rm -f -- "$entry" "$bin"

if [ "${1:-}" = --keep-data ]; then
    echo "Removed tonari. Kept settings, keys and state."
    exit 0
fi
for dir in "$config/tonari" "$state/tonari"; do
    if [ -L "$dir" ]; then echo "leaving symlink $dir untouched" >&2; continue; fi
    if [ "$dir" = "$config/tonari" ]; then
        rm -f -- "$dir/config" "$dir/identity.pem"
    fi
    if [ "$dir" = "$state/tonari" ]; then
        rm -f -- "$dir/client-id" "$dir/audit.jsonl" "$dir/audit.jsonl.1"
    fi
    if [ -d "$dir" ]; then
        rmdir -- "$dir" 2>/dev/null || echo "left other files in $dir"
    fi
done
echo "Removed tonari. System journal retention is unchanged."
