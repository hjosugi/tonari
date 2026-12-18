#!/bin/sh
# Install the latest tonari release into ~/.local/bin and set up a role.
#
#   curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh | sh -s -- server
#   curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh | sh -s -- client
#
# server: this GNOME machine gains virtual monitors (installs a user service)
# client: this machine lends its screen, keyboard and mouse (desktop entry)
#
# Runtime libraries come from the distribution. With pacman, apt or dnf the
# missing ones are installed with sudo; elsewhere `tonari doctor` lists them.
set -eu

ROLE=${1:-}
case "$ROLE" in
    server|client|update|"") ;;
    *) echo "usage: install.sh [server|client|update]" >&2; exit 2 ;;
esac

REPO=hjosugi/tonari
BIN_DIR=${TONARI_BIN_DIR:-$HOME/.local/bin}
case "$BIN_DIR" in /*) ;; *) echo "TONARI_BIN_DIR must be absolute" >&2; exit 2 ;; esac
updating=false
restart=false
if [ "$ROLE" = update ]; then
    updating=true
    [ -x "$BIN_DIR/tonari" ] || { echo "tonari is not installed in $BIN_DIR" >&2; exit 1; }
    unit=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/tonari.service
    entry=${XDG_DATA_HOME:-$HOME/.local/share}/applications/io.github.hjosugi.tonari.desktop
    ROLE=
    if [ -f "$unit" ] && grep -Fxq "ExecStart=$BIN_DIR/tonari serve" "$unit"; then
        ROLE=server
        if systemctl --user is-active --quiet tonari.service; then restart=true; fi
    fi
    if [ -f "$entry" ] && grep -Fxq "Exec=$BIN_DIR/tonari connect" "$entry"; then
        ROLE=client  # client package set includes all server dependencies
    fi
fi
ARCH=$(uname -m)
case "$ARCH" in
    x86_64) ;;
    aarch64)
        echo "no prebuilt binary for $ARCH; install via AUR or build from source with cargo" >&2
        exit 1
        ;;
    *)
        echo "no prebuilt binary for $ARCH; build from source with cargo" >&2
        exit 1
        ;;
esac

need_pkgs() {
    # Print the packages from "$@" that are not installed yet.
    if command -v pacman >/dev/null 2>&1; then
        pacman -T "$@" 2>/dev/null || true
    elif command -v dpkg-query >/dev/null 2>&1; then
        for p in "$@"; do dpkg-query -W -f='${Status}' "$p" 2>/dev/null | grep -q "ok installed" || echo "$p"; done
    elif command -v rpm >/dev/null 2>&1; then
        for p in "$@"; do rpm -q "$p" >/dev/null 2>&1 || echo "$p"; done
    fi
}

install_deps() {
    if command -v pacman >/dev/null 2>&1; then
        set -- gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad-libs gst-plugin-va gst-plugin-pipewire gtk4
        [ -e /usr/lib/libssl.so.3 ] || set -- "$@" openssl-3
        [ "$ROLE" = server ] || set -- "$@" gst-plugin-gtk4
        missing=$(need_pkgs "$@")
        # shellcheck disable=SC2086 # one word per package
        [ -z "$missing" ] || sudo pacman -S --needed $missing
    elif command -v apt-get >/dev/null 2>&1; then
        set -- libgtk-4-1 gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-pipewire
        if ! ldconfig -p 2>/dev/null | grep -q libssl.so.3; then
            if apt-cache show libssl3t64 >/dev/null 2>&1; then set -- "$@" libssl3t64; else set -- "$@" libssl3; fi
        fi
        [ "$ROLE" = server ] || set -- "$@" gstreamer1.0-gtk4
        missing=$(need_pkgs "$@")
        # shellcheck disable=SC2086 # one word per package
        [ -z "$missing" ] || sudo apt-get install -y $missing
    elif command -v dnf >/dev/null 2>&1; then
        set -- openssl-libs gtk4 gstreamer1-plugins-base gstreamer1-plugins-good gstreamer1-plugins-bad-free pipewire-gstreamer
        [ "$ROLE" = server ] || set -- "$@" gstreamer1-plugins-rs
        missing=$(need_pkgs "$@")
        # shellcheck disable=SC2086 # one word per package
        [ -z "$missing" ] || sudo dnf install -y $missing
    else
        echo "unknown package manager; see 'tonari doctor' for what to install"
    fi
}

TMP=$(mktemp -d)
staged=
cleanup() {
    [ -z "$staged" ] || rm -f -- "$staged"
    rm -rf -- "$TMP"
}
trap cleanup EXIT
URL="https://github.com/$REPO/releases/latest/download/tonari-x86_64-linux.tar.gz"
echo "downloading $URL"
curl -fsSL "$URL" -o "$TMP/tonari.tar.gz"
curl -fsSL "$URL.sha256" -o "$TMP/checksum"
expected=$(awk 'NR == 1 {print $1}' "$TMP/checksum")
actual=$(sha256sum "$TMP/tonari.tar.gz" | awk '{print $1}')
if [ -z "$actual" ] || [ "$actual" != "$expected" ]; then
    echo "checksum mismatch" >&2
    exit 1
fi
tar -xzf "$TMP/tonari.tar.gz" -C "$TMP" ./tonari
if [ ! -f "$TMP/tonari" ] || [ -L "$TMP/tonari" ]; then
    echo "invalid package" >&2
    exit 1
fi
if [ -n "$ROLE" ]; then install_deps; fi
mkdir -p "$BIN_DIR"
staged=$(mktemp "$BIN_DIR/.tonari.XXXXXXXX")
install -m 755 "$TMP/tonari" "$staged"
"$staged" identity --help >/dev/null || { echo "release lacks pairing support" >&2; exit 1; }
mv -fT -- "$staged" "$BIN_DIR/tonari"
staged=
echo "installed $BIN_DIR/tonari ($("$BIN_DIR/tonari" --version))"
case ":$PATH:" in *":$BIN_DIR:"*) ;; *) echo "note: $BIN_DIR is not on PATH" ;; esac

if [ "$updating" = true ]; then
    if [ "$restart" = true ]; then systemctl --user restart tonari.service; fi
    echo "Relaunch any running client to use the new version."
elif [ -n "$ROLE" ]; then
    "$BIN_DIR/tonari" setup "$ROLE"
    echo "Verify fingerprints and pair both ends: https://github.com/hjosugi/tonari#pairing-and-upgrading-from-01"
fi
"$BIN_DIR/tonari" doctor || true
