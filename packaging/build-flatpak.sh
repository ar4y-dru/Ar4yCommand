#!/bin/sh
set -eu

cd -- "$(dirname -- "$0")/.."
id=com.ar4y.Ar4yCommander
arch=$(flatpak --default-arch)
out_dir=${DIST_DIR:-dist}
mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd -P)
package="$id-$arch.flatpak"

# Stage only source files. Vendor the lockfile's dependencies before entering
# Flatpak Builder's offline sandbox; keep the user's Cargo config untouched.
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
mkdir -p -- "$stage/source/.cargo"
cp -R -- Cargo.toml Cargo.lock LICENSE Makefile install.sh src data "$stage/source/"
cp -- packaging/print-cups.c "$stage/source/"
cp -- "packaging/$id.json" "$stage/"
(cd -- "$stage/source" && cargo vendor --locked vendor > .cargo/config.toml)

flatpak-builder --user --disable-rofiles-fuse --arch="$arch" --state-dir="$stage/state" \
    --default-branch=stable --repo="$stage/repo" "$stage/build" "$stage/$id.json"
flatpak build-bundle --arch="$arch" --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    "$stage/repo" "$stage/$package" "$id" stable
cp -T --remove-destination -- "$stage/$package" "$out_dir/$package"
printf 'Bundle: %s\n' "$out_dir/$package"
