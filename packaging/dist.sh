#!/bin/sh
# Build the release binary and pack the release tarball for this machine's
# architecture:
#
#   packaging/dist.sh OUTDIR
#
# writes OUTDIR/xdg-desktop-portal-generic-VERSION-ARCH-linux-gnu.tar.gz.
# Release tarballs are built on Debian 12. The binary needs glibc 2.34 or newer
# (the pthread functions moved into libc in 2.34) and links against
# libpipewire-0.3 and libxkbcommon, using only calls every PipeWire 0.3 and 1.x
# release has.
set -eu

out=${1:?usage: packaging/dist.sh OUTDIR}
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

version=$(cargo metadata --no-deps --format-version 1 \
    | sed -n 's/.*"name":"xdg-desktop-portal-generic","version":"\([^"]*\)".*/\1/p')
[ -n "$version" ] || { echo "could not read the crate version" >&2; exit 1; }
name="xdg-desktop-portal-generic-$version-$(uname -m)-linux-gnu"

cargo build --release --locked

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name/data"
install -m755 target/release/xdg-desktop-portal-generic "$stage/$name/"
install -m755 packaging/install.sh "$stage/$name/"
install -m644 data/generic.portal data/org.freedesktop.impl.portal.desktop.generic.service \
    data/xdg-desktop-portal-generic.service "$stage/$name/data/"
install -m644 README.md CHANGELOG.md LICENSE-MIT LICENSE-APACHE THIRD_PARTY_NOTICES.md "$stage/$name/"

mkdir -p "$out"
tar -C "$stage" --owner=0 --group=0 --sort=name -czf "$out/$name.tar.gz" "$name"
echo "$out/$name.tar.gz"
