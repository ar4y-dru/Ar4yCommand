#!/bin/sh
set -eu

repo=https://github.com/ar4y-dru/Ar4yCommand
method=auto
download_only=false
print_plan=false
tag=
installed_version=

fail() { printf '%s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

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
        --native) method=native ;;
        --flatpak) method=flatpak ;;
        --download-only) download_only=true ;;
        --print-plan) print_plan=true ;;
        --installed-version) [ "$#" -ge 2 ] || fail 'Укажите установленную версию.'; installed_version=$2; shift ;;
        -h|--help)
            printf '%s\n' 'Использование: sh install.sh [--version vX.Y.Z] [--native | --flatpak] [--download-only | --print-plan] [--installed-version X.Y.Z]'
            exit 0 ;;
        *) fail "Неизвестный параметр: $1" ;;
    esac
    shift
done

[ "$(uname -s)" = Linux ] || fail 'Установщик предназначен для Linux.'
[ "$(uname -m)" = x86_64 ] || fail "Готовые сборки доступны для x86-64. Сборка из исходников: $repo#сборка-и-нативная-установка-из-исходников"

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
    curl --disable --fail --silent --show-error --location --proto '=https' --proto-redir '=https' --connect-timeout 15 --retry 2 "$@"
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

kind=
manifest=SHA256SUMS
if [ "$method" != flatpak ]; then
    case "${ID:-}:${VERSION_ID:-}" in
        debian:12)
            if has apt-get; then
                kind=deb
                asset="ar4ycommander_${version}_debian12_amd64.deb"
                if [ "$tag" = v0.2.2 ]; then manifest=SHA256SUMS-debian12; fi
            fi ;;
        ubuntu:24.04)
            if has apt-get; then kind=deb; asset="ar4ycommander_${version}_amd64.deb"; fi ;;
        fedora:44)
            if has dnf; then kind=rpm; asset="ar4ycommander-${version}-1.fc44.x86_64.rpm"; fi ;;
    esac
fi
if [ -z "$kind" ]; then
    [ "$method" != native ] || fail "Нативный пакет для ${ID:-неизвестного дистрибутива} ${VERSION_ID:-} не предусмотрен."
    kind=flatpak
    asset=com.ar4y.Ar4yCommander-x86_64.flatpak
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

if [ "$download_only" = true ]; then
    (set -C; cat "$stage/$asset" > "./$asset") || fail "Не удалось записать $asset. Проверьте, нет ли файла с таким именем."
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

case "$kind" in
    deb) as_root apt-get install "$stage/$asset" ;;
    rpm) as_root dnf install "$stage/$asset" ;;
    flatpak)
        prepare_flatpak
        flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
        flatpak install --user --or-update --bundle "$stage/$asset" ;;
esac
printf '%s\n' 'ar4yCommander установлен.'
