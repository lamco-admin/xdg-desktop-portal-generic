#!/bin/sh
# Install xdg-desktop-portal-generic from a release tarball: the same files,
# in the same places, as `make install` from a source checkout.
#
#   sudo ./install.sh              install
#   sudo ./install.sh --uninstall  remove what install put in place
#
# The prefix is fixed at /usr because the D-Bus service file and the systemd
# unit name /usr/libexec/xdg-desktop-portal-generic. DESTDIR stages the files
# under another root, for packaging.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
dest=${DESTDIR:-}
binary=xdg-desktop-portal-generic

# The systemd user unit directory, as `make install` finds it.
unitdir=$(pkg-config --variable=systemduserunitdir systemd 2>/dev/null || true)
[ -n "$unitdir" ] || unitdir=/usr/lib/systemd/user

files="/usr/libexec/$binary
/usr/share/xdg-desktop-portal/portals/generic.portal
/usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.generic.service
$unitdir/xdg-desktop-portal-generic.service"

case "${1:-}" in
    --uninstall)
        echo "$files" | while IFS= read -r f; do
            rm -f "$dest$f" && echo "removed $dest$f"
        done
        exit 0
        ;;
    "") ;;
    *)
        echo "usage: $0 [--uninstall]" >&2
        exit 2
        ;;
esac

install -Dm755 "$here/$binary" "$dest/usr/libexec/$binary"
install -Dm644 "$here/data/generic.portal" "$dest/usr/share/xdg-desktop-portal/portals/generic.portal"
install -Dm644 "$here/data/org.freedesktop.impl.portal.desktop.generic.service" \
    "$dest/usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.generic.service"
install -Dm644 "$here/data/xdg-desktop-portal-generic.service" "$dest$unitdir/xdg-desktop-portal-generic.service"
echo "$files" | while IFS= read -r f; do echo "installed $dest$f"; done
