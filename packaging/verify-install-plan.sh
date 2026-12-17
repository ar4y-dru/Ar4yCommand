#!/bin/sh
set -eu

cd -- "$(dirname -- "$0")/.."
sh -n install.sh
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM

# Point a disposable copy at a fixture, not the host's /etc/os-release.
# shellcheck disable=SC2016
sed 's| /etc/os-release| "$(dirname -- "$0")/os-release"|g' install.sh > "$stage/install.sh"
cat > "$stage/uname" <<'EOF'
#!/bin/sh
case "$1" in
    -s) echo Linux ;;
    -m) echo "$TEST_ARCH" ;;
    *) exit 1 ;;
esac
EOF
printf '#!/bin/sh\nexit 1\n' > "$stage/apt-get"
cp "$stage/apt-get" "$stage/dnf"
cp "$stage/apt-get" "$stage/zypper"
chmod +x "$stage/zypper"
cp "$stage/apt-get" "$stage/pacman"
chmod +x "$stage/uname" "$stage/apt-get" "$stage/dnf" "$stage/pacman"
export PATH="$stage:$PATH"

plan() {
    printf 'ID=%s\nVERSION_ID=%s\n' "$2" "$3" > "$stage/os-release"
    TEST_ARCH=$1 sh "$stage/install.sh" --print-plan --version "$4" ${6:+"$6"} | grep -Fx -- "$5"
}
plan x86_64 linuxmint 22.3 v0.2.8 'deb ar4ycommander_0.2.8_amd64.deb'
plan x86_64 debian 12 v0.2.2 'deb ar4ycommander_0.2.2_debian12_amd64.deb'
plan x86_64 fedora 44 v0.2.8 'rpm ar4ycommander-0.2.8-1.fc44.x86_64.rpm'
plan x86_64 arch '' v0.2.8 'arch ar4ycommander-0.2.8-1-x86_64.pkg.tar.zst'
plan x86_64 arch '' v0.2.3 'flatpak com.ar4y.Ar4yCommander-x86_64.flatpak'
plan aarch64 ubuntu 24.04 v0.2.9 'deb ar4ycommander_0.2.9_arm64.deb'

version=$(sed -n 's/^version = "\([0-9][0-9.]*\)"/\1/p' Cargo.toml | head -n 1)
test -n "$version"
plan x86_64 linuxmint 22.3 "v$version" "deb ar4ycommander_${version}_amd64.deb"
plan x86_64 arch '' "v$version" "arch ar4ycommander-$version-1-x86_64.pkg.tar.zst"
plan aarch64 ubuntu 24.04 "v$version" "deb ar4ycommander_${version}_arm64.deb"
plan aarch64 debian 12 "v$version" "deb ar4ycommander_${version}_debian12_arm64.deb"
plan aarch64 fedora 44 "v$version" "rpm ar4ycommander-$version-1.fc44.aarch64.rpm"
plan aarch64 arch '' "v$version" 'flatpak com.ar4y.Ar4yCommander-aarch64.flatpak'
plan aarch64 ubuntu 24.04 "v$version" 'flatpak com.ar4y.Ar4yCommander-aarch64.flatpak' --flatpak

if TEST_ARCH=aarch64 sh "$stage/install.sh" --print-plan --version v0.2.8 > "$stage/error" 2>&1; then
    echo 'A published x86-64-only release must not select an ARM64 asset.' >&2
    exit 1
fi
grep -F 'нет сборок ARM64' "$stage/error"

for distro in manjaro endeavouros cachyos; do
    plan x86_64 "$distro" '' "v$version" "arch ar4ycommander-$version-1-x86_64.pkg.tar.zst"
done
plan x86_64 pop 24.04 "v$version" "deb ar4ycommander_${version}_amd64.deb"
plan x86_64 zorin 18.1 "v$version" "deb ar4ycommander_${version}_amd64.deb"
plan x86_64 opensuse-leap 16.0 "v$version" "suse ar4ycommander-$version-1.opensuse.leap.x86_64.rpm"
plan x86_64 opensuse-tumbleweed 20261201 "v$version" "suse ar4ycommander-$version-1.opensuse.tumbleweed.x86_64.rpm"
plan aarch64 unknown '' "v$version" "appimage ar4ycommander-$version-aarch64.AppImage" --appimage

plan x86_64 linuxmint 21.3 "v$version" "deb ar4ycommander_${version}_debian12_amd64.deb"
plan x86_64 linuxmint 22.3 "v$version" "deb ar4ycommander_${version}_amd64.deb" --native
plan x86_64 linuxmint 6 "v$version" "deb ar4ycommander_${version}_debian12_amd64.deb"
plan x86_64 debian 13 "v$version" "deb ar4ycommander_${version}_amd64.deb"
plan x86_64 unknown 1 "v$version" "binary ar4ycommander-debian12-x86_64.tar.gz" --binary-archive

# Updating an existing DEB on an unlisted release should retain its ABI.
printf 'ID=linuxmint\nVERSION_ID=99\n' > "$stage/os-release"
printf '#!/bin/sh\necho "install ok installed libglib2.0-0t64 (>= 2.66)"\n' > "$stage/dpkg-query"
chmod +x "$stage/dpkg-query"
TEST_ARCH=x86_64 sh "$stage/install.sh" --print-plan --native --version "v$version" --installed-version 0.2.14 |
    grep -Fx "deb ar4ycommander_${version}_amd64.deb"
