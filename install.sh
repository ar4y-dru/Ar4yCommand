#!/bin/sh
set -eu

repo=https://github.com/ar4y-dru/Ar4yCommand
method=auto
download_only=false
tag=

fail() { printf '%s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version) [ "$#" -ge 2 ] || fail 'После --version укажите тег, например v0.2.2.'; tag=$2; shift ;;
        --native) method=native ;;
        --flatpak) method=flatpak ;;
        --download-only) download_only=true ;;
        -h|--help)
            printf '%s\n' 'Использование: sh install.sh [--version v0.2.2] [--native | --flatpak] [--download-only]'
            exit 0 ;;
        *) fail "Неизвестный параметр: $1" ;;
    esac
    shift
done

[ "$(uname -s)" = Linux ] || fail 'Установщик предназначен для Linux.'
[ "$(uname -m)" = x86_64 ] || fail "Готовые сборки доступны для x86-64. Сборка из исходников: $repo#сборка-и-нативная-установка-из-исходников"
has curl || fail 'Для загрузки нужен curl.'
has sha256sum || fail 'Для проверки нужен sha256sum.'

ID=
VERSION_ID=
if [ -r /etc/os-release ]; then
    . /etc/os-release
elif [ -r /usr/lib/os-release ]; then
    . /usr/lib/os-release
fi

fetch() {
    curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' --connect-timeout 15 --retry 2 "$@"
}

if [ -z "$tag" ]; then
    url=$(fetch --output /dev/null --write-out '%{url_effective}' "$repo/releases/latest")
    case "$url" in "$repo/releases/tag/"*) tag=${url##*/} ;; *) fail 'Не удалось определить последний релиз.' ;; esac
fi
case "$tag" in v[0-9]*) ;; *) fail 'Ожидается тег в формате vX.Y.Z.' ;; esac
version=${tag#v}
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || fail 'Ожидается тег в формате vX.Y.Z.'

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
    if [ "$download_only" = false ]; then
        has flatpak || fail "Для ${ID:-этого дистрибутива} выбрана сборка Flatpak. Установите flatpak или скачайте пакет с --download-only."
        [ "$(id -u)" -ne 0 ] || fail 'Запустите установщик Flatpak от своего пользователя, без sudo.'
    fi
fi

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
    else
        has sudo || fail 'Для нативной установки нужен sudo или запуск от root.'
        sudo "$@"
    fi
}

case "$kind" in
    deb) as_root apt-get install "$stage/$asset" ;;
    rpm) as_root dnf install "$stage/$asset" ;;
    flatpak)
        flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
        flatpak install --user --or-update --bundle "$stage/$asset" ;;
esac
printf '%s\n' 'ar4yCommander установлен.'
