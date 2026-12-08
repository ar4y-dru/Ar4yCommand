#!/bin/sh
set -eu

desktop=$1
test -r "$desktop"
desktop-file-validate "$desktop"
grep -qx 'Type=Application' "$desktop"
grep -qx 'Icon=com.ar4y.Ar4yCommander' "$desktop"
case "${2:-native}" in
    native)
        grep -qx 'Exec=ar4ycommander' "$desktop"
        test -x /usr/bin/ar4ycommander
        ;;
    flatpak)
        grep -Eq '^Exec=/usr/bin/flatpak run .*com\.ar4y\.Ar4yCommander([[:space:]]|$)' "$desktop"
        ;;
    *) exit 2 ;;
esac
if grep -Eiq '^(Hidden|NoDisplay)[[:space:]]*=[[:space:]]*true[[:space:]]*$' "$desktop"; then
    printf '%s\n' "The application is hidden from the launcher: $desktop" >&2
    exit 1
fi
