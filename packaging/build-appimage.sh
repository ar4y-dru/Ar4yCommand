#!/bin/sh
set -eu
cd -- "$(dirname -- "$0")/.."
arch=$(uname -m)
version=$(sed -n 's/^version = "\([0-9.]*\)"/\1/p' Cargo.toml | head -n 1)
test -n "$version"
# AppImage/type2-runtime fedfad51acc2860b2916a1eef32ba4a500ff31ef
case "$arch" in
    x86_64) digest=617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46 ;;
    aarch64) digest=9a72a744d221576c9347ec074243acc5c3c7568896b12714e0e82e9f0bf47900 ;;
    *) exit 1 ;;
esac
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
id=com.ar4y.Ar4yCommander
root="$stage/AppDir"
make install PREFIX=/usr DESTDIR="$root"
install -Dm644 LICENSE "$root/usr/share/doc/ar4ycommander/LICENSE"
cp "data/$id.desktop" "$root/"
cp "data/$id-128.png" "$root/$id.png"
ln -s "$id.png" "$root/.DirIcon"
ln -s usr/bin/ar4ycommander "$root/AppRun"
curl -fsSL --retry 3 "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-$arch" -o "$stage/runtime"
echo "$digest  $stage/runtime" | sha256sum -c -
mksquashfs "$root" "$stage/image" -all-root -noappend -comp gzip -no-progress
cat "$stage/runtime" "$stage/image" > "$stage/ar4y.AppImage"
chmod +x "$stage/ar4y.AppImage"
test "$("$stage/ar4y.AppImage" --appimage-extract-and-run --version)" = "ar4yCommander $version"
out=${DIST_DIR:-dist}
mkdir -p "$out"
install -m755 "$stage/ar4y.AppImage" "$out/ar4ycommander-$version-$arch.AppImage"
