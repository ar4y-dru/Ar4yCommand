#!/bin/sh
set -eu

cd -- "$(dirname -- "$0")/.."
version=$(cargo pkgid --locked)
version=${version##*#}
version=${version##*@}
dpkg --validate-version "$version"
arch=$(dpkg --print-architecture)
maintainer=${DEB_MAINTAINER:-ar4yCommander local packaging <ar4ycommander@localhost>}
if [ "$(printf '%s' "$maintainer" | wc -l)" -ne 0 ] ||
   [ "$(printf '%s' "$maintainer" | tr -d '\r')" != "$maintainer" ]; then
    echo 'DEB_MAINTAINER must be a single line.' >&2
    exit 1
fi

out_dir=${DIST_DIR:-dist}
mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd -P)
package="ar4ycommander_${version}_${arch}.deb"
make build

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
pkgroot="$stage/debian/ar4ycommander"
make install PREFIX=/usr DESTDIR="$pkgroot"
install -Dm644 LICENSE "$pkgroot/usr/share/doc/ar4ycommander/copyright"
mkdir -p -- "$pkgroot/DEBIAN"
cat > "$stage/debian/control" <<'EOF'
Source: ar4ycommander

Package: ar4ycommander
Architecture: any
Description: Two-panel file manager
EOF

depends=$(cd -- "$stage" && dpkg-shlibdeps -O -e "$pkgroot/usr/bin/ar4ycommander")
case "$depends" in
    shlibs:Depends=?*) depends=${depends#shlibs:Depends=} ;;
    *) echo 'Unable to determine shared library dependencies.' >&2; exit 1 ;;
esac
installed_size=$(du -sk --apparent-size -- "$pkgroot/usr" | cut -f1)
cat > "$pkgroot/DEBIAN/control" <<EOF
Package: ar4ycommander
Version: $version
Architecture: $arch
Section: utils
Priority: optional
Installed-Size: $installed_size
Maintainer: $maintainer
Depends: $depends, libarchive13t64 | libarchive13
Recommends: curl, gvfs-backends, libarchive-tools, uudeview, cups-client
Description: Two-panel file manager for Linux
 Native GTK file manager with quick access to common folders and a view
 for network locations provided by GIO/GVfs.
EOF

dpkg-deb --root-owner-group --build "$pkgroot" "$stage/$package"
cp -T --remove-destination -- "$stage/$package" "$out_dir/$package"
printf 'Package: %s\n' "$out_dir/$package"
