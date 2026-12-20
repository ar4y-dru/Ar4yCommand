#!/bin/sh
set -eu

case "$1" in
    arch)
        pacman -Syu --noconfirm --needed rust gtk4 vte4 gvfs gvfs-smb libsecret pkgconf libx11 dbus xorg-server-xvfb xorg-xauth xdotool ttf-dejavu libarchive desktop-file-utils weston
        useradd --create-home archbuilder
        build_dir=$(mktemp -d)
        trap 'rm -rf -- "$build_dir"' EXIT
        mkdir -p "$build_dir/packaging/arch"
        cp -R -- Cargo.toml Cargo.lock LICENSE Makefile install.sh src data "$build_dir/"
        cp -- packaging/arch/PKGBUILD "$build_dir/packaging/arch/"
        chown -R archbuilder:archbuilder "$build_dir"
        (cd "$build_dir/packaging/arch" && runuser -u archbuilder -- makepkg --noconfirm)
        pacman -U --noconfirm "$build_dir"/packaging/arch/ar4ycommander-*.pkg.tar.zst
        sh packaging/verify-launcher.sh /usr/share/applications/com.ar4y.Ar4yCommander.desktop
        dbus-run-session sh packaging/verify-wayland.sh /usr/bin/ar4ycommander
        if [ -d /out ]; then
            cp "$build_dir"/packaging/arch/ar4ycommander-*.pkg.tar.zst /out/
        fi
        ;;
    opensuse)
        # shellcheck source=/dev/null
        . /etc/os-release
        if [ "$ID" = opensuse-tumbleweed ]; then
            zypper --non-interactive removerepo repo-oss
            zypper --non-interactive addrepo --refresh https://downloadcontent.opensuse.org/tumbleweed/repo/oss/ repo-oss
        fi
        for attempt in 1 2 3; do
            if zypper --non-interactive install --no-recommends /usr/bin/rpmbuild cargo rust gcc make pkg-config gtk4-devel vte-devel libsecret-devel libX11-devel dbus-1-daemon xorg-x11-server-Xvfb xauth xdotool dejavu-fonts libarchive13 bsdtar diffutils; then
                break
            fi
            [ "$attempt" -lt 3 ] || exit 1
            sleep "$((attempt * 15))"
            zypper --non-interactive refresh --force || true
        done
        ;;
    *) printf '%s\n' 'Expected arch or opensuse.' >&2; exit 2 ;;
esac

if [ "$1" != arch ]; then
    cargo test --locked
    make build
    version=$(sed -n 's/^version = "\([0-9.]*\)"/\1/p' Cargo.toml | head -n1)
    top=$(mktemp -d)
    suse_id=$(printf '%s' "$ID" | tr - .)
    rpmbuild -bb packaging/opensuse.spec --define "_topdir $top" \
        --define "project_dir $PWD" --define "release_version $version" --define "suse_id $suse_id"
    package="$top/RPMS/x86_64/ar4ycommander-$version-1.$suse_id.x86_64.rpm"
    rpm -Uvh "$package"
    test "$(/usr/bin/ar4ycommander --version)" = "ar4yCommander $version"
    sh install.sh --version "v$version" --print-plan | grep -Fx "suse $(basename "$package")"
    if [ -d /out ]; then cp "$package" /out/; fi
fi
if command -v xvfb-run >/dev/null 2>&1; then
    xvfb-run -a -s '-screen 0 1280x900x24' dbus-run-session sh packaging/verify-search-ui.sh /usr/bin/ar4ycommander
    exit 0
fi

display_file=$(mktemp)
Xvfb -displayfd 3 -screen 0 1280x900x24 -nolisten tcp 3>"$display_file" &
xvfb=$!
trap 'kill "$xvfb" 2>/dev/null || true; wait "$xvfb" 2>/dev/null || true; rm -f -- "$display_file"' EXIT
for _attempt in $(seq 1 50); do
    [ ! -s "$display_file" ] || break
    sleep 0.1
done
[ -s "$display_file" ] || { printf '%s\n' 'Xvfb failed to start.' >&2; exit 1; }
DISPLAY=":$(cat "$display_file")" dbus-run-session sh packaging/verify-search-ui.sh /usr/bin/ar4ycommander
