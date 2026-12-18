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
    server|client|"") ;;
    *) echo "usage: install.sh [server|client]" >&2; exit 2 ;;
esac

REPO=hjosugi/tonari
BIN_DIR=${TONARI_BIN_DIR:-$HOME/.local/bin}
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
trap 'rm -rf "$TMP"' EXIT
URL="https://github.com/$REPO/releases/latest/download/tonari-x86_64-linux.tar.gz"
echo "downloading $URL"
curl -fsSL "$URL" -o "$TMP/tonari.tar.gz"
curl -fsSL "$URL.sha256" -o "$TMP/checksum"
expected=$(awk 'NR == 1 {print $1}' "$TMP/checksum")
actual=$(sha256sum "$TMP/tonari.tar.gz" | awk '{print $1}')
[ -n "$actual" ] && [ "$actual" = "$expected" ] || { echo "checksum mismatch" >&2; exit 1; }
tar -xzf "$TMP/tonari.tar.gz" -C "$TMP" ./tonari
if [ -n "$ROLE" ]; then install_deps; fi
"$TMP/tonari" --version
mkdir -p "$BIN_DIR"
install -m 755 "$TMP/tonari" "$BIN_DIR/tonari"
echo "installed $BIN_DIR/tonari ($("$BIN_DIR/tonari" --version))"
case ":$PATH:" in *":$BIN_DIR:"*) ;; *) echo "note: $BIN_DIR is not on PATH" ;; esac

if [ -n "$ROLE" ]; then
    "$BIN_DIR/tonari" setup "$ROLE"
    echo "Verify fingerprints and pair both ends: https://github.com/hjosugi/tonari#pairing-and-upgrading-from-01"
fi
"$BIN_DIR/tonari" doctor || true
