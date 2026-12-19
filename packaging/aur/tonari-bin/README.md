# Arch Linux package

This local recipe packages the published x86_64 archive for v0.5.0.
Build as an ordinary user in a temporary directory. Review the PKGBUILD first.

```sh
work=$(mktemp -d)
cp packaging/aur/tonari-bin/PKGBUILD "$work"
(cd "$work" && makepkg -s && pacman -Qlp ./*.pkg.tar.zst)
```

Install with `sudo pacman -U "$work"/*.pkg.tar.zst`. Run `/usr/bin/tonari setup client`
or `/usr/bin/tonari setup server` as the desktop user, then pair as described
in the main README using `/usr/share/tonari/pair.sh`. Check `command -v tonari`
if an earlier user installation shadows the package.

Upgrade with pacman and restart active clients and servers. Before removing
the package, disable any user service you configured and remove the corresponding
user launchers. Pacman leaves personal configuration and pairing keys in place.

For a new release, update `pkgver`, reset `pkgrel` to 1 and check each archive
against its release digest before recording the new checksums. Only add aarch64
to `arch` when its asset, `source_aarch64` and `sha256sums_aarch64` exist.
Regenerate `.SRCINFO` with `makepkg --printsrcinfo > .SRCINFO`.
