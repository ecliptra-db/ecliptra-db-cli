#!/usr/bin/env bash
# Packages a static binary as a .deb: build-deb.sh <version> <amd64|arm64> <binary> <out-dir>
# Run from the repository root.
set -euo pipefail

version=$1 arch=$2 binary=$3 out=$4

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
chmod 755 "$root"

install -Dm755 "$binary" "$root/usr/bin/ecliptra"
install -Dm644 LICENSE "$root/usr/share/doc/ecliptra/copyright"
mkdir "$root/DEBIAN"
# "~" makes apt sort 0.2.0~rc.1 before 0.2.0. The file name keeps the "-", because GitHub
# renames release assets that contain "~".
cat > "$root/DEBIAN/control" <<CONTROL
Package: ecliptra
Version: ${version/-/\~}
Architecture: $arch
Maintainer: ecliptra-db <ecliptra-db@users.noreply.github.com>
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Recommends: ca-certificates
Section: database
Priority: optional
Homepage: https://github.com/ecliptra-db/ecliptra-db-cli
Description: Declarative schema management for Postgres
 Compares the schema you want, written as plain SQL, with the live database,
 shows the exact DDL, flags risky changes and applies it in one transaction.
CONTROL

mkdir -p "$out"
dpkg-deb --build --root-owner-group "$root" "$out/ecliptra_${version}_${arch}.deb"
