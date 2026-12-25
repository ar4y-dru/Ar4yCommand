#!/bin/sh
set -eu

repo=https://github.com/ar4y-dru/Ar4yCommand
method=auto
download_only=false
print_plan=false
from_build=false
tag=
installed_version=

fail() { printf '%s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

user_data_dir() {
    case "${XDG_DATA_HOME:-}" in
        /*) printf '%s\n' "$XDG_DATA_HOME" ;;
        *) printf '%s\n' "$HOME/.local/share" ;;
    esac
}

refresh_user_menu() {
    if has update-desktop-database; then
        update-desktop-database "$1" ||
            printf '%s\n' 'Ярлык установлен. Не удалось обновить кэш приложений.' >&2
    fi
}

prefer_arch_package_launcher() {
    [ "$(id -u)" -ne 0 ] || return 0
    data_dir=$(user_data_dir)
    relative=applications/com.ar4y.Ar4yCommander.desktop
    desktop="/usr/share/$relative"
    launcher="$data_dir/$relative"
    [ -f "$desktop" ] || return 0
    if [ -L "$launcher" ]; then
        export_dir="${FLATPAK_USER_DIR:-"$data_dir/flatpak"}/exports/share"
        [ "$(readlink -- "$launcher")" = "$export_dir/$relative" ] || return 0
    elif [ -f "$launcher" ]; then
        grep -Fxq -e "Exec=$HOME/.local/bin/ar4ycommander" -e "Exec=\"$HOME/.local/bin/ar4ycommander\"" "$launcher" || return 0
        [ "$(sed '/^Exec=/d' "$launcher")" = "$(sed '/^Exec=/d' "$desktop")" ] || return 0
    else
        return 0
    fi
    temporary=$(mktemp "$data_dir/applications/.ar4ycommander.XXXXXX")
    if sed 's|^Exec=.*|Exec=/usr/bin/ar4ycommander|' "$desktop" > "$temporary" &&
        chmod 644 "$temporary" && mv -fT -- "$temporary" "$launcher"; then
        refresh_user_menu "$data_dir/applications"
    else
        rm -f -- "$temporary"
        return 1
    fi
}

link_flatpak_launcher() {
    data_dir=$(user_data_dir)
    export_dir="${FLATPAK_USER_DIR:-"$data_dir/flatpak"}/exports/share"
    for relative in applications/com.ar4y.Ar4yCommander.desktop \
        icons/hicolor/128x128/apps/com.ar4y.Ar4yCommander.png; do
        source="$export_dir/$relative"
        target="$data_dir/$relative"
        [ -f "$source" ] || continue
        if [ -e "$target" ] || [ -L "$target" ]; then
            continue
        fi
        if ! mkdir -p -- "$(dirname -- "$target")" || ! ln -s -- "$source" "$target"; then
            printf 'Не удалось добавить ссылку в меню: %s\n' "$target" >&2
        fi
    done
    if [ -f "$data_dir/applications/com.ar4y.Ar4yCommander.desktop" ]; then
        refresh_user_menu "$data_dir/applications"
    fi
}

install_from_build() {
    [ "$(id -u)" -ne 0 ] || fail 'Для установки в свой профиль запустите скрипт без sudo.'
    [ -n "${HOME:-}" ] || fail 'Переменная HOME не задана.'
    has make || fail 'Для установки из сборки нужен make.'
    source_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
    binary="$HOME/.local/bin/ar4ycommander"
    case "$binary" in /*) ;; *) fail 'HOME должен быть абсолютным путём.' ;; esac
    data_dir=$(user_data_dir)
    [ -x "$source_dir/target/release/ar4ycommander" ] ||
        fail 'Сначала выполните make build в каталоге исходников.'
    exec_path=$(AR4Y_EXEC_PATH="$binary" awk 'BEGIN {
        path = ENVIRON["AR4Y_EXEC_PATH"]
        if (path ~ /[[:cntrl:]]/) exit 1
        printf "\""
        for (i = 1; i <= length(path); i++) {
            c = substr(path, i, 1)
            if (c == "\\") printf "%s", "\\\\\\\\"
            else if (c == "\"" || c == "$" || c == "`") printf "%s%s", "\\\\", c
            else if (c == "%") printf "%%%%"
            else printf "%s", c
        }
        printf "\""
    }') || fail 'Путь к приложению содержит управляющие символы.'

    make -C "$source_dir" install PREFIX="$HOME/.local" BINDIR="$HOME/.local/bin" DATADIR="$data_dir" DESTDIR= RELEASE_BIN=target/release/ar4ycommander
    desktop="$data_dir/applications/com.ar4y.Ar4yCommander.desktop"
    launcher=$(mktemp "$data_dir/applications/.ar4ycommander.XXXXXX")
    trap 'rm -f -- "$launcher"' EXIT
    trap 'exit 1' HUP INT TERM
    while IFS= read -r line; do
        case "$line" in
            Exec=*) printf 'Exec=%s\n' "$exec_path" ;;
            *) printf '%s\n' "$line" ;;
        esac
    done < "$desktop" > "$launcher"
    chmod 644 "$launcher"
    mv -fT -- "$launcher" "$desktop"
    refresh_user_menu "$data_dir/applications"
    printf 'Ярлык ar4yCommander установлен: %s\nЗапуск из терминала: %s\n' "$desktop" "$binary"
}

prepare_flatpak() {
    has flatpak && return
    case " ${ID:-} ${ID_LIKE:-} " in
        *" arch "*) set -- pacman -S --needed flatpak ;;
        *" opensuse"*|*" suse "*) set -- zypper install flatpak ;;
        *" debian "*|*" ubuntu "*) set -- apt-get install flatpak ;;
        *" fedora "*|*" rhel "*) set -- dnf install flatpak ;;
        *" alpine "*) set -- apk add flatpak ;;
        *)
            if has pacman; then set -- pacman -S --needed flatpak
            elif has zypper; then set -- zypper install flatpak
            elif has apt-get; then set -- apt-get install flatpak
            elif has dnf; then set -- dnf install flatpak
            elif has apk; then set -- apk add flatpak
            fi ;;
    esac
    [ "$#" -gt 0 ] || fail 'Установите Flatpak средствами вашего дистрибутива и повторите запуск.'
    has "$1" || fail "Команда $1 недоступна. Установите Flatpak средствами вашего дистрибутива."
    [ -t 0 ] || fail "Установите Flatpak командой sudo $* или запустите скрипт в терминале."
    printf 'Установить Flatpak командой sudo %s? [y/N] ' "$*"
    read -r answer || answer=
    case "$answer" in
        y|Y|yes|YES|д|Д|да|Да) as_root "$@" ;;
        *) fail 'Установка Flatpak отменена.' ;;
    esac
    has flatpak || fail 'Команда flatpak недоступна после установки.'
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version) [ "$#" -ge 2 ] || fail 'После --version укажите тег, например v0.2.2.'; tag=$2; shift ;;
        --appimage) method=appimage ;;
        --binary-archive) method=binary; download_only=true ;;
        --native) method=native ;;
        --flatpak) method=flatpak ;;
        --download-only) download_only=true ;;
        --print-plan) print_plan=true ;;
        --from-build) from_build=true ;;
        --installed-version) [ "$#" -ge 2 ] || fail 'Укажите установленную версию.'; installed_version=$2; shift ;;
        -h|--help)
            printf '%s\n' 'Использование: sh install.sh [--version vX.Y.Z] [--native | --flatpak | --appimage | --binary-archive] [--download-only | --print-plan] [--installed-version X.Y.Z]'
            printf '%s\n' 'Установка локальной сборки: sh install.sh --from-build'
            exit 0 ;;
        *) fail "Неизвестный параметр: $1" ;;
    esac
    shift
done

[ "$(uname -s)" = Linux ] || fail 'Установщик предназначен для Linux.'
if [ "$from_build" = true ]; then
    if [ "$method" != auto ] || [ -n "$tag$installed_version" ] ||
        [ "$download_only" = true ] || [ "$print_plan" = true ]; then
        fail 'Используйте --from-build отдельно от параметров загрузки.'
    fi
    install_from_build
    exit 0
fi
arch=$(uname -m)
case "$arch" in
    x86_64) deb_arch=amd64 ;;
    aarch64) deb_arch=arm64 ;;
    *) fail "Нет готовых сборок для $arch. Сборка из исходников: $repo#сборка-и-нативная-установка-из-исходников" ;;
esac

ID=
ID_LIKE=
VERSION_ID=
if [ -r /etc/os-release ]; then
    # shellcheck source=/dev/null
    . /etc/os-release
elif [ -r /usr/lib/os-release ]; then
    # shellcheck source=/dev/null
    . /usr/lib/os-release
fi

fetch() {
    has curl || fail 'Для загрузки нужен curl.'
    curl --disable --fail --silent --show-error --location --proto '=https' --proto-redir '=https' --connect-timeout 15 --speed-limit 1 --speed-time 45 --retry 2 "$@"
}

if [ -z "$tag" ]; then
    url=$(fetch --output /dev/null --write-out '%{url_effective}' "$repo/releases/latest")
    case "$url" in "$repo/releases/tag/"*) tag=${url##*/} ;; *) fail 'Не удалось определить последний релиз.' ;; esac
fi
case "$tag" in v[0-9]*) ;; *) fail 'Ожидается тег в формате vX.Y.Z.' ;; esac
version=${tag#v}
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || fail 'Ожидается тег в формате vX.Y.Z.'
if [ -n "$installed_version" ]; then
    printf '%s\n' "$installed_version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || fail 'Некорректная установленная версия.'
    latest=$(printf '%s\n' "$version" "$installed_version" | sort -V | tail -n 1)
    if [ "$latest" = "$installed_version" ]; then
        printf 'Установленная версия %s актуальна.\n' "$installed_version"
        exit 0
    fi
fi

# Releases through v0.2.8 were published only for x86-64.
if [ "$arch" = aarch64 ] && [ "$(printf '%s\n' "$version" 0.2.8 | sort -V | tail -n 1)" = 0.2.8 ]; then
    fail "Для $tag нет сборок ARM64. Выберите более новый релиз или соберите приложение из исходников."
fi

kind=
manifest=SHA256SUMS
modern=false
if [ "$(printf '%s\n' 0.2.14 "$version" | sort -V | head -n 1)" = 0.2.14 ]; then modern=true; fi
if [ "$method" = binary ]; then
    kind=binary
    asset="ar4ycommander-debian12-$arch.tar.gz"
elif [ "$method" = appimage ]; then
    [ "$modern" = true ] || fail 'AppImage доступен с версии 0.2.14.'
    kind=appimage
    asset="ar4ycommander-$version-$arch.AppImage"
elif [ "$method" != flatpak ]; then
    case "${ID:-}:${VERSION_ID:-}" in
        debian:12|linuxmint:21|linuxmint:21.*|ubuntu:22.04|linuxmint:6)
            if has apt-get; then
                kind=deb
                asset="ar4ycommander_${version}_debian12_${deb_arch}.deb"
                if [ "$tag" = v0.2.2 ]; then manifest=SHA256SUMS-debian12; fi
            fi ;;
        debian:13|linuxmint:7|ubuntu:24.04|linuxmint:22|linuxmint:22.*|pop:24.04|zorin:18|zorin:18.*)
            if has apt-get; then kind=deb; asset="ar4ycommander_${version}_${deb_arch}.deb"; fi ;;
        fedora:44)
            if has dnf; then kind=rpm; asset="ar4ycommander-${version}-1.fc44.${arch}.rpm"; fi ;;
        opensuse-leap:16.0|opensuse-tumbleweed:*)
            if [ "$modern" = true ] && [ "$arch" = x86_64 ] && has zypper; then
                kind=suse
                suse_id=$(printf '%s' "$ID" | tr - .)
                asset="ar4ycommander-$version-1.$suse_id.$arch.rpm"
            fi ;;
        arch:*|manjaro:*|endeavouros:*|cachyos:*)
            if [ "$arch" = x86_64 ] && has pacman && [ "$(printf '%s\n' 0.2.6 "$version" | sort -V | head -n 1)" = 0.2.6 ]; then
                kind=arch
                asset="ar4ycommander-${version}-1-x86_64.pkg.tar.zst"
            fi ;;
    esac
    # Keep an existing DEB installation on its original ABI after a distro upgrade.
    if [ -z "$kind" ] && [ -n "$installed_version" ] && has apt-get && has dpkg-query; then
        depends=$(dpkg-query -W -f='${Status} ${Depends}' ar4ycommander 2>/dev/null || :)
        case "$depends" in
            "install ok installed "*libglib2.0-0t64*) kind=deb; asset="ar4ycommander_${version}_${deb_arch}.deb" ;;
            "install ok installed "*libglib2.0-0*) kind=deb; asset="ar4ycommander_${version}_debian12_${deb_arch}.deb" ;;
        esac
    fi
fi
if [ -z "$kind" ]; then
    [ "$method" != native ] || fail "Нативный пакет для ${ID:-неизвестного дистрибутива} ${VERSION_ID:-} не предусмотрен."
    kind=flatpak
    asset="com.ar4y.Ar4yCommander-$arch.flatpak"
fi

if [ "$print_plan" = true ]; then
    printf '%s %s\n' "$kind" "$asset"
    exit 0
fi

has sha256sum || fail 'Для проверки нужен sha256sum.'
[ "$kind" != flatpak ] || [ "$download_only" = true ] || [ "$(id -u)" -ne 0 ] ||
    fail 'Запустите установщик Flatpak от своего пользователя, без sudo.'

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
base="$repo/releases/download/$tag"
printf 'Linux: %s %s. Релиз %s, пакет %s\n' "${ID:-?}" "${VERSION_ID:-?}" "$tag" "$asset"
fetch --output "$stage/checksums" "$base/$manifest"
hash=$(awk -v file="$asset" '$2 == file || $2 == "*" file { hash = $1; count++ } END { if (count == 1) print hash }' "$stage/checksums")
printf '%s\n' "$hash" | grep -Eq '^[[:xdigit:]]{64}$' || fail "В $manifest нет однозначной контрольной суммы для $asset."
fetch --output "$stage/$asset" "$base/$asset"
(cd "$stage" && printf '%s  %s\n' "$hash" "$asset" | sha256sum -c -)

if [ "$download_only" = true ] || [ "$kind" = appimage ]; then
    (set -C; cat "$stage/$asset" > "./$asset") || fail "Не удалось записать $asset. Проверьте, нет ли файла с таким именем."
    if [ "$kind" = appimage ]; then chmod u+x "./$asset"; fi
    printf 'Сохранён файл %s\n' "$asset"
    exit 0
fi

as_root() {
    if [ "$(id -u)" -eq 0 ]; then "$@"
    elif has sudo; then sudo "$@"
    elif has doas; then doas "$@"
    else
        fail 'Для установки пакетов нужен sudo, doas или запуск от root.'
    fi
}

warn_native_path() {
    old_ifs=$IFS
    IFS=:
    # shellcheck disable=SC2086
    set -- $PATH
    IFS=$old_ifs
    for dir in "$@"; do
        [ -n "$dir" ] || dir=.
        candidate="$dir/ar4ycommander"
        if [ "$candidate" != /usr/bin/ar4ycommander ] && [ -x "$candidate" ]; then
            printf 'Внимание: %s может перекрывать /usr/bin/ar4ycommander.\n' "$candidate" >&2
        fi
    done
}

warn_native_launchers() {
    for binary in /usr/local/bin/ar4ycommander "$HOME/.local/bin/ar4ycommander" \
        "$HOME/.local/opt/ar4ycommander/ar4ycommander"; do
        if [ -x "$binary" ]; then
            printf 'Внимание: %s может перекрывать /usr/bin/ar4ycommander.\n' "$binary" >&2
        fi
    done
    warn_native_path
    relative=applications/com.ar4y.Ar4yCommander.desktop
    for launcher in "$(user_data_dir)/$relative" "/usr/local/share/$relative"; do
        if [ -f "$launcher" ] && ! grep -Fxq 'Exec=/usr/bin/ar4ycommander' "$launcher"; then
            printf 'Внимание: ярлык %s может перекрывать ярлык пакета. Проверьте строку Exec=.\n' "$launcher" >&2
        fi
    done
}

case "$kind" in
    deb) as_root apt-get install "$stage/$asset" ;;
    suse) as_root zypper install "$stage/$asset" ;;
    rpm) as_root dnf install "$stage/$asset" ;;
    arch)
        as_root pacman -U "$stage/$asset"
        prefer_arch_package_launcher ||
            printf '%s\n' 'Пакет установлен. Не удалось обновить старый пользовательский ярлык.' >&2 ;;
    flatpak)
        prepare_flatpak
        flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
        flatpak install --user --or-update --bundle "$stage/$asset"
        link_flatpak_launcher ;;
esac
if [ "$kind" != flatpak ]; then
    warn_native_launchers
fi
printf '%s\n' 'ar4yCommander установлен.'
