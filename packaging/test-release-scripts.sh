#!/bin/sh
set -eu

scripts=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT HUP INT TERM

fail() {
    printf 'release script test failed: %s\n' "$*" >&2
    exit 1
}

expect_fail() {
    if "$@" >/dev/null 2>&1; then
        fail "command unexpectedly succeeded: $*"
    fi
}

release="$work/release"
mkdir "$release"
printf 'alpha artifact\n' >"$release/alpha.tar.gz"
printf 'zeta artifact\n' >"$release/zeta.deb"

sh "$scripts/generate-checksums.sh" "$release"
sh "$scripts/verify-checksums.sh" "$release"
cp "$release/SHA256SUMS" "$work/good"

sh "$scripts/generate-checksums.sh" "$release"
cmp "$work/good" "$release/SHA256SUMS"

sed 's/^[0-9a-f]\{64\}  //' "$release/SHA256SUMS" >"$work/names"
printf 'alpha.tar.gz\nzeta.deb\n' >"$work/expected-names"
cmp "$work/expected-names" "$work/names"
if grep -F '  SHA256SUMS$' "$release/SHA256SUMS" >/dev/null; then
    fail 'manifest includes itself'
fi

printf 'changed after signing\n' >>"$release/alpha.tar.gz"
expect_fail sh "$scripts/verify-checksums.sh" "$release"
sh "$scripts/generate-checksums.sh" "$release"
cp "$release/SHA256SUMS" "$work/good"

hash=$(sed -n '1s/ .*//p' "$work/good")
upper=$(printf '%s' "$hash" | tr 'a-f' 'A-F')
sed "1s/^[0-9a-f]\{64\}/$upper/" "$work/good" >"$release/SHA256SUMS"
expect_fail sh "$scripts/verify-checksums.sh" "$release"

sed '1s/^\([0-9a-f]\{64\}\)  /\1 /' "$work/good" >"$release/SHA256SUMS"
expect_fail sh "$scripts/verify-checksums.sh" "$release"

sed '1s/  .*/  ..\/escape/' "$work/good" >"$release/SHA256SUMS"
expect_fail sh "$scripts/verify-checksums.sh" "$release"

{
    cat "$work/good"
    sed -n '1p' "$work/good"
} >"$release/SHA256SUMS"
expect_fail sh "$scripts/verify-checksums.sh" "$release"

sed '1s/  .*/  SHA256SUMS/' "$work/good" >"$release/SHA256SUMS"
expect_fail sh "$scripts/verify-checksums.sh" "$release"

cp "$work/good" "$release/SHA256SUMS"
printf '%064d  missing.bin\n' 0 >>"$release/SHA256SUMS"
expect_fail sh "$scripts/verify-checksums.sh" "$release"

cp "$work/good" "$release/SHA256SUMS"
printf 'unexpected\n' >"$release/extra.bin"
expect_fail sh "$scripts/verify-checksums.sh" "$release"
rm "$release/extra.bin"

: >"$release/SHA256SUMS"
expect_fail sh "$scripts/verify-checksums.sh" "$release"

cp "$work/good" "$release/SHA256SUMS"
ln -s alpha.tar.gz "$release/listed-link"
sh "$scripts/generate-checksums.sh" "$release"
expect_fail sh "$scripts/verify-checksums.sh" "$release"
rm "$release/listed-link"

notes="$work/release-notes.md"
sh "$scripts/render-release-notes.sh" v0.3.10 >"$notes"
grep -F '# ar4yCommander v0.3.10' "$notes" >/dev/null
grep -F 'https://raw.githubusercontent.com/ar4y-dru/Ar4yCommand/main/docs/icons/ubuntu.svg' "$notes" >/dev/null
grep -F 'https://github.com/ar4y-dru/Ar4yCommand/releases/download/v0.3.10/ar4ycommander_0.3.10_amd64.deb' "$notes" >/dev/null
grep -F 'ar4ycommander-0.3.10-1.opensuse.tumbleweed.x86_64.rpm' "$notes" >/dev/null
expect_fail sh "$scripts/render-release-notes.sh"
expect_fail sh "$scripts/render-release-notes.sh" v0.3

printf 'release scripts: ok\n'
