#!/bin/sh
set -eu
binary=$(realpath -- "$1")
stage=$(mktemp -d)
trap 'exit 1' INT TERM
trap 'if [ -n "${app:-}" ]; then kill "$app" 2>/dev/null || true; wait "$app" 2>/dev/null || true; fi; rm -rf -- "$stage"' EXIT
cd "$stage"
printf 'search fixture\n' > fixture.txt
XDG_CONFIG_HOME="$stage/config" GTK_A11Y=none GDK_BACKEND=x11 "$binary" &
app=$!
window=$(timeout 12s xdotool search --sync --onlyvisible --name '^ar4yCommander$' | head -1)
test -n "$window"
timeout 5s xdotool windowfocus --sync "$window"
xdotool key alt+F7
timeout 10s xdotool search --sync --onlyvisible --name 'Поиск файлов'
