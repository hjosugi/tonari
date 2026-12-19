#!/bin/sh
# Exercise the real CLI and scripts with a disposable HOME, a local package,
# no package installation and no access to a real systemd user manager.
set -eu
cd "$(dirname "$0")/.."
exe=$(realpath "${1:-${CARGO_TARGET_DIR:-target}/debug/tonari}")
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export HOME="$work/home" XDG_STATE_HOME="$work/state" XDG_DATA_HOME="$work/data"
export XDG_CONFIG_HOME="$work/config" TONARI_BIN_DIR="$work/bin"
export PATH="$work/tools:$PATH" FIXTURE="$work"
mkdir -p "$work/tools" "$work/pkg" "$HOME"
cp "$exe" "$work/pkg/tonari"
tar -C "$work/pkg" -czf "$work/test.tar.gz" .
sha256sum "$work/test.tar.gz" > "$work/test.sha256"
export TEST_ARCH
TEST_ARCH=$(uname -m)
cat > "$work/tools/uname" <<'SH'
#!/bin/sh
if [ "$*" = -m ]; then echo "$TEST_ARCH"; else exec /usr/bin/uname "$@"; fi
SH
cat > "$work/tools/curl" <<'SH'
#!/bin/sh
set -eu
echo "$2" >> "$FIXTURE/urls"
url="https://github.com/hjosugi/tonari/releases/latest/download/tonari-$TEST_ARCH-linux.tar.gz"
case "$2" in
    "$url.sha256") cp "$FIXTURE/test.sha256" "$4" ;;
    "$url") cp "$FIXTURE/test.tar.gz" "$4" ;;
    *) exit 1 ;;
esac
SH
cat > "$work/tools/systemctl" <<'SH'
#!/bin/sh
echo "$*" >> "$FIXTURE/service.log"
case "$*" in *is-active*) test ! -f "$FIXTURE/inactive" ;; esac
SH
printf '#!/bin/sh\nexit 0\n' > "$work/tools/pacman"
printf '#!/bin/sh\nexit 1\n' > "$work/tools/sudo"
chmod +x "$work"/tools/*
bin=$TONARI_BIN_DIR/tonari
cfg=$XDG_CONFIG_HOME/tonari
state=$XDG_STATE_HOME/tonari
unit=$XDG_CONFIG_HOME/systemd/user/tonari.service
entry=$XDG_DATA_HOME/applications/io.github.hjosugi.tonari.desktop

# The fixture stays native. Exercise both URL pairs and reject unsupported CPUs
# before any download. Each release runner also executes its own real binary.
if TEST_ARCH=armv7l ./install.sh client >/dev/null 2>&1; then exit 1; fi
[ ! -e "$work/urls" ] && [ ! -e "$bin" ] || exit 1
TEST_ARCH=x86_64 ./install.sh client >/dev/null
TEST_ARCH=aarch64 ./update.sh >/dev/null
[ "$(wc -l < "$work/urls")" -eq 4 ]
[ -s "$entry" ]
[ -x "$bin" ]
pin=$("$bin" identity)
printf '[client]\nhost = e14\n[server]\nallow = 127.0.0.1\n' > "$cfg/config"
./pair.sh client e14 "$pin"
other=$(printf '%064d' 1)
if ./pair.sh client e14 "$other" 2>/dev/null; then exit 1; fi
if ./pair.sh server invalid 2>/dev/null; then exit 1; fi
grep -Fxq "e14 = $pin" "$cfg/config"
./update.sh >/dev/null
if grep -q tonari.service "$work/service.log" 2>/dev/null; then exit 1; fi
./install.sh server >/dev/null
[ -s "$unit" ]
./pair.sh server "$pin"
./pair.sh server "$other"
./pair.sh server "$pin"
grep -Fxq "clients = $pin, $other" "$cfg/config"
grep -Fxq 'allow = 127.0.0.1' "$cfg/config"
grep -Fxq 'host = e14' "$cfg/config"
: > "$work/service.log"
"$bin" update >/dev/null
grep -Fxq -- '--user restart tonari.service' "$work/service.log"
touch "$work/inactive"
: > "$work/service.log"
./update.sh >/dev/null
if grep -Eq 'restart|enable' "$work/service.log"; then exit 1; fi
[ "$pin" = "$("$bin" identity)" ]
echo bad > "$work/test.sha256"
if ./update.sh >/dev/null 2>&1; then exit 1; fi
[ "$pin" = "$("$bin" identity)" ]
mkdir -p "$state"
profile=$state/view-e14-7290.ini
printf '[client]\nsize = auto\nlocal_cursor = false\n' > "$profile"
"$bin" uninstall --keep-data
[ -s "$profile" ]
[ -s "$cfg/identity.pem" ]
[ -s "$cfg/config" ]
for file in "$unit" "$entry" "$bin"; do [ ! -e "$file" ]; done
grep -Fxq -- '--user disable --now tonari.service' "$work/service.log"
sha256sum "$work/test.tar.gz" > "$work/test.sha256"
./install.sh client >/dev/null
[ "$pin" = "$("$bin" identity)" ]
[ -s "$profile" ]
cp "$profile" "$state/view-other-9x.ini"
ln -s "$profile" "$state/view-link-7291.ini"
touch "$state/view-private-7292.ini"
touch "$state/client-id" "$state/audit.jsonl" "$state/audit.jsonl.1" "$cfg/unrelated"
"$bin" uninstall
[ ! -e "$profile" ]
[ -s "$state/view-other-9x.ini" ]
[ -L "$state/view-link-7291.ini" ]
[ -f "$state/view-private-7292.ini" ]
rm -- "$state/view-other-9x.ini" "$state/view-link-7291.ini" "$state/view-private-7292.ini"
./uninstall.sh
for file in "$entry" "$bin" "$cfg/identity.pem" "$cfg/config" "$state"; do [ ! -e "$file" ]; done
[ -e "$cfg/unrelated" ]
./uninstall.sh
echo "install, update, uninstall: ok"
