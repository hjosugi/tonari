#!/bin/sh
# Trust a public key fingerprint already verified on the other device.
set -eu
usage() {
    echo "usage: pair.sh server CLIENT_FINGERPRINT | pair.sh client HOST SERVER_FINGERPRINT" >&2
    exit 2
}
case "${1:-}" in
    server) [ "$#" -eq 2 ] || usage; section=server; key=clients; pin=$2 ;;
    client)
        [ "$#" -eq 3 ] || usage
        section=peers; key=$2; pin=$3
        case "$key" in ""|-*|*[!a-zA-Z0-9_:.-]*) usage ;; esac ;;
    *) usage ;;
esac
case "$pin" in *[!a-fA-F0-9]*) usage ;; esac
[ "${#pin}" -eq 64 ] || usage
dir=${XDG_CONFIG_HOME:-$HOME/.config}/tonari
case "$dir" in /*) ;; *) echo "expected absolute XDG_CONFIG_HOME" >&2; exit 1 ;; esac
umask 077
mkdir -p "$dir"
config=$dir/config
# Serialize concurrent pairings without leaving a lock file.
exec 9<"$dir"
flock -x 9
if [ -L "$config" ] || { [ -e "$config" ] && [ ! -f "$config" ]; }; then
    echo "expected regular file: $config" >&2
    exit 1
fi
src=$config
[ -e "$src" ] || src=/dev/null
tmp=$(mktemp "$dir/.pair.XXXXXXXX")
trap 'rm -f -- "$tmp"' EXIT
awk -v section="$section" -v key="$key" -v pin="$pin" '
    function trim(s) { sub(/^[[:space:]]+/, "", s); sub(/[[:space:]]+$/, "", s); return s }
    function fail(s) { print s > "/dev/stderr"; bad=1; exit 1 }
    BEGIN { pin=tolower(pin) }
    {
        text=trim($0)
        if (text ~ /^\[.*\]$/) current=trim(substr(text, 2, length(text)-2))
        eq=index(text, "=")
        if (current != section || !eq || trim(substr(text,1,eq-1)) != key) { print; next }
        if (++found > 1) fail("duplicate keys: check the config before pairing")
        old=trim(substr(text,eq+1))
        gsub(/^"|"$/, "", old)
        if (section == "peers") {
            if (old != "" && ("x" tolower(old)) != ("x" pin)) fail("different server already pinned: verify and remove it manually")
            print key " = " pin
        } else {
            n=split(old, list, /[ ,]+/)
            for (i=1; i<=n; i++) {
                if (list[i]=="") continue
                if (length(list[i]) != 64 || list[i] ~ /[^0-9a-fA-F]/) fail("invalid existing client fingerprint")
                if (("x" tolower(list[i])) == ("x" pin)) paired=1
            }
            if (paired) print
            else print key " = " (old == "" ? "" : old ", ") pin
        }
    }
    END {
        if (!bad && !found) {
            if (current != section) print "\n[" section "]"
            print key " = " pin
        }
    }
' "$src" > "$tmp"
if ! cmp -s "$src" "$tmp"; then
    mv -T -- "$tmp" "$config"
    if [ "$section" = server ]; then
        if [ -f "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/tonari.service" ]; then
            systemctl --user restart tonari.service
        else
            echo "Restart tonari serve to load the new client."
        fi
    fi
fi
echo "Paired in $config"
