#!/bin/sh
# Builds target/salvor_VERSION_ARCH.deb from the release build. It runs on the
# distribution it was built on, and newer ones. Needs dpkg-dev.
set -eu
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
arch=$(dpkg --print-architecture)
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
pkg=$root/salvor
umask 022
make -s install DESTDIR="$pkg" PREFIX=/usr
strip --strip-unneeded "$pkg"/usr/bin/*
doc=$pkg/usr/share/doc/salvor
install -Dm644 data/copyright "$doc/copyright"
printf 'salvor (%s) unstable; urgency=medium\n\n  * See the project history.\n\n -- The Salvor authors <echza@users.noreply.github.com>  %s\n' \
    "$version" "$(LC_ALL=C date -Ru -d "@$(git log -1 --format=%ct 2>/dev/null || date +%s)")" | gzip -9n >"$doc/changelog.gz"

# Library packages the programs need, as the distribution names them.
mkdir "$root/debian"
printf 'Source: salvor\n\nPackage: salvor\nArchitecture: any\n' >"$root/debian/control"
depends=$(cd "$root" && dpkg-shlibdeps -O salvor/usr/bin/* 2>/dev/null | sed -n 's/^shlibs:Depends=//p')
mkdir "$pkg/DEBIAN"
cat >"$pkg/DEBIAN/control" <<END
Package: salvor
Version: $version
Architecture: $arch
Maintainer: The Salvor authors <echza@users.noreply.github.com>
Installed-Size: $(du -sk "$pkg/usr" | cut -f1)
Depends: $depends
Recommends: udisks2, polkitd | policykit-1
Section: admin
Priority: optional
Homepage: https://github.com/echza/yc.github.io
Description: recover deleted and formatted files
 Finds deleted files on disks, memory cards and disk images, also after
 formatting or when partitions are lost. Reads NTFS, FAT, exFAT, ext2/3/4,
 XFS, btrfs and HFS+, and finds about 60 file types by content alone. The
 searched disk is only ever read.
 .
 Contains a GTK application (salvor) and a command line tool (salvor-cli).
END
(cd "$pkg" && find usr -type f -exec md5sum {} + >DEBIAN/md5sums)
out=target/salvor_${version}_$arch.deb
dpkg-deb --root-owner-group -Zxz --build "$pkg" "$out" >/dev/null
echo "$out"
