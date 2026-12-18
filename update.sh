#!/bin/sh
# Update the existing installation. Keep both roles, service state and pairing.
set -eu
if [ "$#" -ne 0 ]; then echo "usage: update.sh" >&2; exit 2; fi
case "$0" in
    */update.sh) exec sh "$(dirname -- "$0")/install.sh" update ;;
esac
# Also support curl | sh for machines still running a pre-update release.
tmp=$(mktemp)
trap 'rm -f -- "$tmp"' EXIT
curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh -o "$tmp"
sh "$tmp" update
