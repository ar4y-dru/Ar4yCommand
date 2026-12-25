#!/bin/sh
set -eu

cd -- "$(dirname -- "$0")/.."

version=$(sed -n 's/^version = "\([0-9][0-9.]*\)"/\1/p' Cargo.toml | head -n 1)
lock_version=$(awk '
    /^name = "ar4ycommander"$/ { found = 1; next }
    found && /^version = "/ {
        sub(/^version = "/, "")
        sub(/"$/, "")
        print
        exit
    }
' Cargo.lock)
pkgbuild_version=$(sed -n 's/^pkgver=\([0-9][0-9.]*\)$/\1/p' packaging/arch/PKGBUILD | head -n 1)
metainfo_version=$(sed -n 's/.*<release version="\([0-9][0-9.]*\)".*/\1/p' data/com.ar4y.Ar4yCommander.metainfo.xml | head -n 1)

test -n "$version" || { echo 'Cargo.toml: version not found' >&2; exit 1; }
for pair in "Cargo.lock:$lock_version" "PKGBUILD:$pkgbuild_version" "metainfo:$metainfo_version"; do
    name=${pair%%:*}
    value=${pair#*:}
    if [ "$value" != "$version" ]; then
        echo "Version mismatch: Cargo.toml=$version, $name=$value" >&2
        exit 1
    fi
done

expected=${1:-}
if [ -n "$expected" ]; then
    expected=${expected#v}
    if [ "$expected" != "$version" ]; then
        echo "Expected tag/version $expected, but project version is $version" >&2
        exit 1
    fi
fi

printf 'Version %s is consistent in Cargo.toml, Cargo.lock, PKGBUILD and metainfo.\n' "$version"
