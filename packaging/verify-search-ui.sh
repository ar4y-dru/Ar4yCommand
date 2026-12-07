#!/bin/sh
set -eu
export LC_ALL=C.UTF-8
binary=$(realpath -- "$1")
test_dir=$(dirname "$(realpath -- "$0")")
shift
stage=$(mktemp -d)
trap 'exit 1' INT TERM
trap 'if [ -n "${app:-}" ]; then kill "$app" 2>/dev/null || true; wait "$app" 2>/dev/null || true; fi; rm -rf -- "$stage"' EXIT
mkdir -p "$stage/source" "$stage/destination" "$stage/config/ar4yCommander"
mkdir -p "$stage/data/applications"
cat > "$stage/data/applications/ar4y-test-editor.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Test editor
Exec=$stage/editor %f
MimeType=text/plain;
EOF
printf '[Default Applications]\ntext/plain=ar4y-test-editor.desktop;\n' > "$stage/config/mimeapps.list"
cat > "$stage/editor" <<EOF
#!/bin/sh
printf '%s\n' "\$1" > "$stage/edited"
EOF
chmod +x "$stage/editor"
printf '[Options]\nremember-layout=true\nremember-directories=true\n[Session]\ncompact-1=1\nright=file://%s\n' \
    "$stage/destination" > "$stage/config/ar4yCommander/settings.ini"
cd "$stage/source"
printf 'search fixture\n' > fixture.txt
start_native() {
    HOME="$stage/destination" XDG_CONFIG_HOME="$stage/config" XDG_DATA_HOME="$stage/data" GTK_A11Y=none GDK_BACKEND=x11 GDK_SCALE=1 GDK_DPI_SCALE=1 \
        GSK_RENDERER=cairo GTK_THEME=Adwaita:dark "$binary" "$@" &
    app=$!
}

focus_main() {
    window=$(timeout 12s xdotool search --sync --onlyvisible --name '^ar4yCommander$' | head -1)
    test -n "$window"
    timeout 5s xdotool windowfocus --sync "$window"
    sleep 0.3
}

open_search() {
    search=
    for _attempt in 1 2 3; do
        xdotool key --clearmodifiers alt+F7
        search=$(timeout 3s xdotool search --sync --onlyvisible --name 'Поиск файлов' | head -1)
        [ -z "$search" ] || break
    done
    [ -n "$search" ] || { printf '%s\n' 'The search dialog did not open.' >&2; exit 1; }
}

if [ "${AR4Y_SMOKE_SEARCH_ONLY:-0}" = 1 ]; then
    "$binary" "$@" &
    app=$!
    focus_main
    open_search
    printf '%s\n' 'Search dialog opened successfully.'
    exit 0
fi

# Queue a real copy through the dialog and check the file on disk.
cc "$test_dir/send-x11-keys.c" -lX11 -ldl -o "$stage/send-keys"
start_native "$@"
focus_main
copy=
"$stage/send-keys" Tab
"$stage/send-keys" Tab
for _attempt in 1 2; do
    "$stage/send-keys" Insert
    "$stage/send-keys" F5
    copy=$(timeout 2s xdotool search --sync --onlyvisible --name '^Копировать ' | head -1)
    [ -z "$copy" ] || break
done
[ -n "$copy" ] || {
    printf '%s\n' 'The copy dialog did not open.' >&2
    exit 1
}
timeout 5s xdotool windowfocus --sync "$copy"
"$stage/send-keys" F2
for _attempt in $(seq 1 50); do
    [ ! -f "$stage/destination/fixture.txt" ] || break
    sleep 0.1
done
cmp fixture.txt "$stage/destination/fixture.txt"

sleep 0.3
timeout 5s xdotool windowfocus --sync "$window"
"$stage/send-keys" F3
preview=$(timeout 5s xdotool search --sync --onlyvisible --name '/source/fixture\.txt$' | head -1)
test -n "$preview"
timeout 5s xdotool windowfocus --sync "$preview"
"$stage/send-keys" Escape
timeout 5s xdotool windowfocus --sync "$window"
"$stage/send-keys" F4
for _attempt in $(seq 1 50); do
    [ ! -s "$stage/edited" ] || break
    sleep 0.1
done
grep -Fqx "$stage/source/fixture.txt" "$stage/edited"

# Change each panel independently, then check the saved session.
"$stage/send-keys" Control_L F1
"$stage/send-keys" Tab
"$stage/send-keys" Control_L F2
"$stage/send-keys" Control_L q
for _attempt in $(seq 1 50); do
    kill -0 "$app" 2>/dev/null || break
    sleep 0.1
done
grep -qx 'compact-0=1' "$stage/config/ar4yCommander/settings.ini"
grep -qx 'compact-1=0' "$stage/config/ar4yCommander/settings.ini"
wait "$app"
start_native "$@"
focus_main
open_search
printf '%s\n' 'F3 preview, F4 editing, queued copy, panel views and search passed.'
