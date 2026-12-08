#!/bin/sh
set -eu

stage=$(mktemp -d)
compositor=
app=
# shellcheck disable=SC2317
cleanup() {
    for pid in "$app" "$compositor"; do
        if [ -n "$pid" ]; then
            kill "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done
    rm -rf -- "$stage"
}
trap cleanup EXIT
trap 'exit 1' INT TERM
export XDG_RUNTIME_DIR="$stage/runtime" XDG_CONFIG_HOME="$stage/config"
mkdir -m 700 "$XDG_RUNTIME_DIR"
unset DISPLAY
export WAYLAND_DISPLAY=ar4y-smoke GDK_BACKEND=wayland GSK_RENDERER=cairo GTK_A11Y=none

weston --backend=headless --socket="$WAYLAND_DISPLAY" --idle-time=0 --no-config >"$stage/weston.log" 2>&1 &
compositor=$!
for _attempt in $(seq 1 80); do
    [ ! -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ] || break
    kill -0 "$compositor" 2>/dev/null || break
    sleep 0.1
done
if [ ! -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]; then
    cat "$stage/weston.log" >&2
    exit 1
fi

WAYLAND_DEBUG=client "$@" >"$stage/client.log" 2>&1 &
app=$!
for _attempt in $(seq 1 120); do
    if grep -Eq 'xdg_toplevel[^.]*\.set_app_id\("com\.ar4y\.Ar4yCommander"\)' "$stage/client.log" &&
        grep -Eq 'xdg_surface[^.]*\.ack_configure\(' "$stage/client.log" &&
        grep -Eq 'wl_surface[^.]*\.attach\(wl_buffer' "$stage/client.log" &&
        kill -0 "$app" 2>/dev/null; then
        printf '%s\n' 'ar4yCommander rendered a native Wayland window.'
        exit 0
    fi
    kill -0 "$app" 2>/dev/null || break
    sleep 0.1
done
tail -80 "$stage/client.log" >&2
exit 1
