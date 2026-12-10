"""Exercise file operations on real GTK panels under Xvfb and an isolated D-Bus."""

import errno
import json
import os
import re
import struct
import subprocess as sp
import sys
import tempfile
import time
import zipfile
import zlib
from pathlib import Path

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib


def x(*args):
    return sp.check_output(("xdotool", *map(str, args)), text=True, timeout=5).strip()


def wait_for(check, description):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        try:
            result = check()
            if result:
                return result
        except GLib.Error:
            # A dialog may close, invalidating a node during a tree walk.
            pass
        time.sleep(0.075)
    raise AssertionError(f"Timed out: {description}")


def nodes(root):
    if root is not None:
        yield root
        for i in range(root.get_child_count()):
            yield from nodes(root.get_child_at_index(i))


def find(title, name=None, role=None, *, ready=False, index=0):
    def match():
        windows = (
            node
            for node in nodes(Atspi.get_desktop(0))
            if node.get_role() in (Atspi.Role.FRAME, Atspi.Role.DIALOG)
            and node.get_name() == title
        )
        window = next(windows, None)
        matches = (
            node
            for node in nodes(window)
            if (name is None or node.get_name() == name)
            and (role is None or node.get_role() == role)
            and node.get_state_set().contains(Atspi.StateType.SHOWING)
            and (not ready or node.get_state_set().contains(Atspi.StateType.SENSITIVE))
        )
        for i, node in enumerate(matches):
            if i == index:
                return node
        return None

    return wait_for(match, (title, name, role, index))


def visible_window(title):
    try:
        matches = x("search", "--onlyvisible", "--name", "^" + re.escape(title) + "$")
        return matches.splitlines()[0] if matches else None
    except sp.CalledProcessError:
        return None


def window_id(title):
    try:
        return wait_for(lambda: visible_window(title), title)
    except AssertionError:
        try:
            visible = x("search", "--onlyvisible", "--name", ".").splitlines()
        except (sp.CalledProcessError, sp.TimeoutExpired):
            visible = []
        print("Visible windows:", visible)
        print("GTK:", [(node.get_role_name(), node.get_name())
                       for node in nodes(Atspi.get_desktop(0))
                       if node.get_role() in (Atspi.Role.FRAME, Atspi.Role.DIALOG, Atspi.Role.LABEL)
                       and node.get_name()], flush=True)
        raise


def focus(title):
    x("windowfocus", "--sync", window_id(title))


def point(title, node):
    geometry = dict(
        line.split("=")
        for line in x("getwindowgeometry", "--shell", window_id(title)).splitlines()
    )
    rect = node.get_component_iface().get_extents(Atspi.CoordType.WINDOW)
    assert rect.width > 0 and rect.height > 0, node.get_name()
    return int(geometry["X"]) + rect.x + rect.width // 2, int(geometry["Y"]) + rect.y + rect.height // 2


def click(title, node):
    x("mousemove", *point(title, node), "click", 1)


def button(title, label):
    click(title, find(title, label, Atspi.Role.PUSH_BUTTON, ready=True))


MAIN = "ar4yCommander"


def cell(name, index=0):
    return find(MAIN, name, Atspi.Role.TABLE_CELL, index=index)


def key(*keys):
    sp.run([send_keys, *keys], check=True, timeout=5)


def enter(title, value):
    focus(title)
    key("Control_L", "a")
    x("type", "--", value)
    key("Return")


def window_action_call(method, action, *args):
    return sp.check_output(
        ["gdbus", "call", "--session", "--dest", "com.ar4y.Ar4yCommander",
         "--object-path", "/com/ar4y/Ar4yCommander/window/1",
         "--method", f"org.gtk.Actions.{method}", action, *args],
        text=True, timeout=5,
    )


def activate_action(action, arguments="[]"):
    window_action_call("Activate", action, arguments, "{}")


def navigate_from(marker, destination):
    focus(MAIN)
    click(MAIN, cell(marker))
    key("Control_L", "l")
    x("type", "--", destination)
    key("Return")


def status_starts(prefix):
    def shown():
        return any(
            node.get_role() == Atspi.Role.LABEL
            and node.get_state_set().contains(Atspi.StateType.SHOWING)
            and node.get_name().startswith(prefix)
            for node in nodes(find(MAIN, MAIN))
        )

    wait_for(shown, prefix)


def row_dialog(name, title, *keys):
    # A monitor refresh can complete between finding a row and selecting it.
    # Only retry opening the dialog; never retry confirming an operation.
    for _ in range(4):
        focus(MAIN)
        click(MAIN, cell(name))
        key(*keys)
        for _ in range(5):
            if visible_window(title):
                return
            time.sleep(0.1)
    focus(title)  # Emit diagnostics on failure.


def click_last_context_item(name):
    # On X11 GTK exposes the popover as a separate surface, without its
    # actions in AT-SPI. Click rather than scroll to catch a clipped last row.
    focus(MAIN)
    main_id = window_id(MAIN)
    x("mousemove", *point(MAIN, cell(name)), "click", 3)

    def popup():
        try:
            ids = x("search", "--onlyvisible", "--name", "^ar4ycommander$").splitlines()
            for wid in ids:
                if wid == main_id:
                    continue
                rect = dict(line.split("=") for line in x("getwindowgeometry", "--shell", wid).splitlines())
                if int(rect["HEIGHT"]) > 100:  # Ignore tooltips and utility surfaces.
                    return rect
        except sp.CalledProcessError:
            pass
        return None

    rect = wait_for(popup, "context menu")
    x("mousemove", int(rect["X"]) + int(rect["WIDTH"]) // 2,
      int(rect["Y"]) + int(rect["HEIGHT"]) - 25, "click", 1)


def start(binary, base, left, right):
    runtime = base / "runtime"
    runtime.mkdir(mode=0o700, exist_ok=True)
    app = sp.Popen(
        [binary],
        cwd=left,
        env=dict(
            os.environ,
            HOME=str(right),
            XDG_CONFIG_HOME=str(base / "config"),
            XDG_CACHE_HOME=str(base / "cache"),
            XDG_DATA_HOME=str(base / "data"),
            XDG_RUNTIME_DIR=os.environ.get("XDG_RUNTIME_DIR", str(runtime)),
            XDG_STATE_HOME=str(base / "state"),
            GTK_A11Y="atspi",
            GDK_BACKEND="x11",
            GDK_SCALE="1",
            GDK_DPI_SCALE="1",
            GSK_RENDERER="cairo",
            GTK_THEME="Adwaita",
            LC_ALL="C.UTF-8",
        ),
    )
    try:
        focus(MAIN)
    except Exception:
        stop(app)
        raise
    return app


def stop(app):
    if app.poll() is None:
        app.terminate()
        app.wait(timeout=5)


def file_flows(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    unpacked = left / "unpacked"
    unpacked.mkdir()
    (left / "original.txt").write_bytes(b"archive fixture\n")
    app = start(binary, base, left, right)
    try:
        cell("original.txt")
        (left / "external.txt").write_bytes(b"external fixture\n")
        cell("external.txt")  # Loaded by the local monitor, without Ctrl+R.

        click_last_context_item("original.txt")
        focus("Комментарий")
        click("Комментарий", find("Комментарий", "Текст комментария", Atspi.Role.TEXT))
        x("type", "test comment")
        button("Комментарий", "Сохранить")
        find(MAIN, "Комментарий сохранён.", Atspi.Role.LABEL)
        assert os.getxattr(left / "original.txt", "user.ar4ycommander.comment") == b"test comment"

        click(MAIN, cell("original.txt"))
        key("Control_L", "m")
        title = "Групповое переименование"
        focus(title)
        click(title, find(title, role=Atspi.Role.TEXT))
        key("Control_L", "a")
        x("type", "batch-[C][E]")
        button(title, "Проверить имена")
        button(title, "Переименовать")
        renamed = left / "batch-001.txt"
        wait_for(renamed.exists, "batch rename")
        assert not (left / "original.txt").exists()

        title = "Упаковать: укажите имя с .tar.gz или .zip"
        row_dialog(renamed.name, title, "Alt_L", "F5")
        enter(title, "test.zip")
        archive = right / "test.zip"
        wait_for(archive.exists, "ZIP creation")
        with zipfile.ZipFile(archive) as zipped:
            assert zipped.read(renamed.name) == renamed.read_bytes()

        focus(MAIN)
        click(MAIN, cell(archive.name))
        key("Return")
        # Two rows now have the same name. Right-hand one is inside the ZIP.
        click(MAIN, cell(renamed.name, index=1))
        key("F3")
        title = renamed.name
        button(title, "Закрыть")
        wait_for(lambda: visible_window(title) is None, "preview closed")
        focus(MAIN)
        click(MAIN, cell(unpacked.name))
        key("Return")
        find(MAIN, "В этой папке нет видимых объектов", Atspi.Role.LABEL)
        title = f"Извлечь — {renamed.name}?"
        row_dialog(renamed.name, title, "F5")
        focus(title)
        key("F2")
        extracted = unpacked / renamed.name
        wait_for(extracted.exists, "archive member extracted with F5")
        assert extracted.read_bytes() == renamed.read_bytes()
    finally:
        stop(app)


def queue_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    old, new = left / "waiting.txt", left / "added.txt"
    old.write_bytes(b"waiting job\n")
    new.write_bytes(b"added job\n")
    state = base / "state" / "ar4ycommander"
    state.mkdir(mode=0o700, parents=True)
    queue = state / "copy-queue.json"
    # A waiting job saved by the previous session: raw path bytes, dev, inode,
    # and ctime. Add another copy in the UI, then restart before either runs.
    src, dst = old.stat(), right.stat()
    ctime, nsec = divmod(src.st_ctime_ns, 1_000_000_000)
    queue.write_text(json.dumps([1, [[list(os.fsencode(right)), [dst.st_dev, dst.st_ino],
                                    False, None, [[list(os.fsencode(old)),
                                                   [src.st_dev, src.st_ino, ctime, nsec]]]]]]))
    app = start(binary, base, left, right)
    try:
        find(MAIN, "Продолжить", Atspi.Role.PUSH_BUTTON)
        title = f"Копировать — {new.name}?"
        row_dialog(new.name, title, "F5")
        focus(title)
        key("F2")
        wait_for(lambda: len(json.loads(queue.read_text())[1]) == 2, "saved copy from F5")
        assert not any((right / source.name).exists() for source in (old, new))
        focus(MAIN)
        key("Control_L", "q")
        assert app.wait(timeout=5) == 0
    finally:
        stop(app)
    app = start(binary, base, left, right)
    try:
        assert not any((right / source.name).exists() for source in (old, new))
        button(MAIN, "Продолжить")
        for source in (old, new):
            dest = right / source.name
            wait_for(dest.exists, f"resumed copy of {source.name}")
            assert source.read_bytes() == dest.read_bytes()
        wait_for(lambda: json.loads(queue.read_text()) == [2, [], None], "empty queue")
    finally:
        stop(app)


def recovery_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    first, second, third = (left / name for name in ("first.txt", "second.txt", "third.txt"))
    first.write_bytes(b"finished copy")
    second.write_bytes(b"source of a conflict")
    third.write_bytes(b"unstarted copy")
    existing = right / second.name
    existing.write_bytes(b"keep existing data")
    journal = base / "state" / "ar4ycommander"
    app = start(binary, base, left, right)
    try:
        click(MAIN, cell(first.name))
        try:
            x("keydown", "Control_L")
            click(MAIN, cell(second.name))
            click(MAIN, cell(third.name))
        finally:
            x("keyup", "Control_L")
        key("F5")
        button("Копировать — объектов: 3?", "Копировать")
        focus("Конфликт копирования")
        assert (right / first.name).read_bytes() == b"finished copy"
        assert not (right / third.name).exists()
        assert len(list(journal.glob("operation-*.json"))) == 1
        # No graceful shutdown: the second object is still in progress.
        app.kill()
        assert app.wait(timeout=5) < 0
    finally:
        stop(app)
    app = start(binary, base, left, right)
    try:
        title = "Журнал операций"
        find(MAIN, "Продолжить", Atspi.Role.PUSH_BUTTON)
        assert not (right / third.name).exists()
        click(MAIN, find(MAIN, "В очереди: 1"))
        # GTK positions the popover in a separate X11 surface. Invoke the
        # button's accessible action rather than using its window coordinates.
        action = find(MAIN, "Открыть журнал операций", Atspi.Role.PUSH_BUTTON, ready=True)
        assert action.get_action_iface().do_action(0)
        focus(title)
        window = find(title, title)
        labels = [
            node.get_name() for node in nodes(window) if node.get_role() == Atspi.Role.LABEL
        ]
        expected = (
            "Подтверждено: 1. Проверено: 1 из 3.",
            f"Последние завершённые: {first}",
            f"Результат не подтверждён: {second}",
        )
        normalized = [" ".join(label.split()) for label in labels]
        assert any(all(part in label for part in expected) for label in normalized), labels
        assert (right / first.name).read_bytes() == b"finished copy"
        assert existing.read_bytes() == b"keep existing data"
        assert second.read_bytes() == b"source of a conflict"
        button(title, "Пометить проверенным")
        wait_for(lambda: not list(journal.glob("operation-*.json")), "dismissed journal note")
        button(MAIN, "Продолжить")
        wait_for((right / third.name).exists, "resumed only the unstarted item")
        assert (right / third.name).read_bytes() == third.read_bytes()
        assert (right / first.name).read_bytes() == b"finished copy"
        assert existing.read_bytes() == b"keep existing data"
    finally:
        stop(app)


def panel_flows(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    (left / "from-left.txt").write_bytes(b"copy to right")
    (right / "from-right.txt").write_bytes(b"copy to left")
    app = start(binary, base, left, right)
    try:
        cell("from-left.txt")
        cell("from-right.txt")
        # Activate the GTK window action used by File → Compare folders.
        activate_action("compare-directories")
        title = "Сравнение папок"
        focus(title)
        button(title, "Сравнить")
        click(title, find(title, "from-left.txt", Atspi.Role.LABEL))
        button(title, "Копировать вправо →")
        title = "Скопировать выбранные различия?"
        focus(title)
        button(title, "Копировать")
        dest = right / "from-left.txt"
        wait_for(dest.exists, "copy from comparison")
        assert dest.read_bytes() == b"copy to right"
        assert not (left / "from-right.txt").exists()

        (left / "drag.txt").write_bytes(b"drag to right")
        source = point(MAIN, cell("drag.txt"))
        dest_xy = point(MAIN, cell("from-right.txt"))
        focus(MAIN)
        x("mousemove", *source, "sleep", "0.1", "mousedown", 1)
        try:
            # Let Xdnd negotiate with the target as the pointer crosses the panes.
            for step in range(1, 11):
                x("mousemove", *(a + (b - a) * step // 10 for a, b in zip(source, dest_xy)))
                time.sleep(0.05)
            x("mousemove", dest_xy[0] + 2, dest_xy[1], "sleep", "0.25")
        finally:
            x("mouseup", 1)
        title = "Скопировать файлы?"
        focus(title)
        find(title, role=Atspi.Role.LABEL, name="Скопировать файлы?")
        button(title, "Скопировать")
        dest = right / "drag.txt"
        wait_for(dest.exists, "drag-and-drop copy")
        assert dest.read_bytes() == b"drag to right"

        for i in (1, 2):
            folder = left / f"search-{i}"
            folder.mkdir()
            (folder / f"hit-{i}.txt").write_bytes(f"result {i}".encode())
        focus(MAIN)
        click(MAIN, cell("from-left.txt"))
        key("Alt_L", "F7")
        title = "Поиск файлов"
        focus(title)
        click(title, find(title, role=Atspi.Role.TEXT))
        x("type", "hit-*.txt")
        button(title, "Начать поиск")
        button(title, "Все результаты в панель")
        click(MAIN, cell("search-1/hit-1.txt"))
        try:
            x("keydown", "Control_L")
            click(MAIN, cell("search-2/hit-2.txt"))
        finally:
            x("keyup", "Control_L")
        key("F5")
        focus("Копировать — объектов: 2?")
        key("F2")
        for i in (1, 2):
            dest = right / f"hit-{i}.txt"
            wait_for(dest.exists, f"copy of search result {i}")
            assert dest.read_bytes() == f"result {i}".encode()
    finally:
        stop(app)


def cross_volume_flow(binary, base):
    left, home = base / "left", base / "home"
    left.mkdir()
    home.mkdir()
    (home / "initial.txt").touch()
    source = left / "tree"
    (source / "nested").mkdir(parents=True)
    payload = Path("nested") / "payload"
    content = source / payload
    content.write_bytes(b"cross-volume fixture")
    content.chmod(0o640)
    os.utime(content, (1_500_000_000, 1_500_000_001))
    alias = Path("hard-link")
    os.link(content, source / alias)
    # Keep HOME on the source filesystem so GIO can use the isolated trash.
    # Open the other filesystem via the real location entry.
    with tempfile.TemporaryDirectory(dir="/dev/shm") as tmp:
        right = Path(tmp)
        assert left.stat().st_dev != right.stat().st_dev
        attribute = "user.ar4ycommander.fixture"
        with tempfile.NamedTemporaryFile(dir=right) as probe:
            try:
                os.setxattr(probe.name, attribute, b"probe")
            except OSError as error:
                # Older tmpfs versions don't implement the user.* namespace.
                if error.errno != errno.EOPNOTSUPP:
                    raise
                with_xattr = False
            else:
                with_xattr = True
        if with_xattr:
            os.setxattr(content, attribute, b"metadata")
        app = start(binary, base, left, home)
        try:
            click(MAIN, cell("initial.txt"))
            key("Control_L", "l")
            enter(MAIN, str(right))
            find(MAIN, "В этой папке нет видимых объектов", Atspi.Role.LABEL)
            row_dialog(source.name, "Переместить — tree?", "F6")
            button("Переместить — tree?", "Переместить")
            trashed = base / "data" / "Trash" / "files" / source.name
            wait_for(trashed.is_dir, "source sent to isolated trash")
            assert not source.exists()
            assert (trashed / payload).read_bytes() == b"cross-volume fixture"
            moved = right / source.name
            assert (moved / payload).read_bytes() == b"cross-volume fixture"
            assert (moved / payload).samefile(moved / alias)
            assert (moved / payload).stat().st_mode & 0o7777 == 0o640
            assert (moved / payload).stat().st_mtime_ns == 1_500_000_001_000_000_000
            if with_xattr:
                assert os.getxattr(moved / payload, attribute) == b"metadata"
        finally:
            stop(app)


def preview_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    (left / "folder").mkdir()
    text, image, binary_file, long_line = "a-text.txt", "b-picture.dat", "c-binary.dat", "d-long.txt"
    (left / text).write_text("left fixture\n")
    (right / "right.txt").write_text("right fixture\n")
    (left / binary_file).write_bytes(b"not\0text")
    (left / long_line).write_bytes(b"x" * (160 * 1024))

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    # A real PNG with the wrong extension; the loader checks the contents.
    (left / image).write_bytes(
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", 96, 48, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress((b"\0" + b"\x10\x87\xac" * 96) * 48))
        + chunk(b"IEND", b"")
    )
    area = "Панель предпросмотра"
    text_name = "Текст предпросмотра"
    image_name = "Изображение предпросмотра"
    hint = "Выберите локальный файл в активной панели."

    def showing(name):
        for node in nodes(find(MAIN, MAIN, Atspi.Role.FRAME)):
            if node.get_name() == name and node.get_state_set().contains(Atspi.StateType.SHOWING):
                return node

    def shows_text(expected):
        def matches():
            node = showing(text_name)
            return node is not None and Atspi.Text.get_text(node, 0, -1) == expected

        wait_for(matches, "matching inline text")
        assert not showing(image_name)

    app = start(binary, base, left, right)
    try:
        click(MAIN, cell(text))
        assert not showing(area)
        key("Control_L", "p")
        find(MAIN, area)
        shows_text("left fixture\n")

        key("F3")
        title = str(left / text)
        button(title, "Закрыть")
        wait_for(lambda: visible_window(title) is None, "F3 viewer closed")
        focus(MAIN)

        click(MAIN, cell(text))
        key("Insert")  # Advances the cursor even though the next row is not selected.
        find(MAIN, "Выбрано: 0 из 5 · Курсор: " + image)
        find(MAIN, image_name)
        find(MAIN, "96 × 48 пикс.")
        assert not showing(text_name)
        key("Down")
        find(MAIN, "Доступны текст UTF-8 и изображения PNG, JPEG, GIF и WebP.")
        assert not showing(image_name)

        click(MAIN, cell(long_line))
        find(MAIN, "Показано начало файла")
        shows_text("x" * 4096)

        click(MAIN, cell(text))
        shows_text("left fixture\n")
        click(MAIN, cell("right.txt"))
        shows_text("right fixture\n")
        key("Tab")
        shows_text("left fixture\n")

        click(MAIN, cell("folder"))
        find(MAIN, hint)
        assert not showing(text_name)
        assert not cell(text).get_state_set().contains(Atspi.StateType.SELECTED)
        key("Control_L", "Down")  # Move GTK list focus without changing selection.
        key("space")
        shows_text("left fixture\n")
        assert cell(text).get_state_set().contains(Atspi.StateType.SELECTED)

        click(MAIN, find(MAIN, "Предпросмотр", ready=True))
        wait_for(lambda: not showing(area), "inline preview hidden")
        click(MAIN, cell("right.txt"))
        assert not showing(text_name)
        key("Control_L", "p")
        shows_text("right fixture\n")
        click(MAIN, cell("folder"))
        key("Return")
        find(MAIN, "В этой папке нет видимых объектов")
        find(MAIN, hint)
        assert not showing(text_name)
    finally:
        stop(app)


def command_palette_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    left_file, right_file = left / "left-only.txt", right / "right-only.txt"
    left_file.write_bytes(b"left fixture\n")
    right_file.write_bytes(b"right fixture\n")
    settings = base / "config" / "ar4yCommander" / "settings.ini"
    palette = "Палитра команд"
    heading = "Закреплённые"
    compare, compare_dialog = "Сравнить папки", "Сравнение папок"
    journal = "Журнал операций"
    batch = "Групповое переименование"

    def open_palette():
        focus(MAIN)
        key("Control_L", "k")
        focus(palette)
        entry = find(palette, "Поиск команд", Atspi.Role.TEXT)
        wait_for(lambda: entry.get_state_set().contains(Atspi.StateType.FOCUSED),
                 "palette search focused on open")

    def search(query, label):
        key("Control_L", "a")
        x("type", "--", query)
        find(palette, label, Atspi.Role.LABEL)

    def pin_button(label):
        find(palette, label, Atspi.Role.PUSH_BUTTON, ready=True)

    def labels():
        return {
            node.get_name() for node in nodes(find(palette, palette))
            if node.get_role() == Atspi.Role.LABEL
            and node.get_state_set().contains(Atspi.StateType.SHOWING)
        }

    def saved_settings():
        try:
            return settings.read_bytes()
        except FileNotFoundError:
            return None

    def close_result(title):
        focus(title)
        wait_for(lambda: visible_window(palette) is None, "palette closed on execution")
        button(title, "Закрыть")
        wait_for(lambda: visible_window(title) is None, f"{title} closed")

    app = start(binary, base, left, right)
    try:
        open_palette()
        search("compare", compare)
        find(palette, "Выполнить", Atspi.Role.PUSH_BUTTON, ready=True)
        pin_button("Закрепить")
        search("no-matching-command-9274", "Команды не найдены. Попробуйте другой запрос.")
        key("Return")
        # Keep typing in the same dialog after Enter, without restoring focus.
        # This also waits for GTK to handle Enter before checking for a stale launch.
        search("journal", journal)
        assert visible_window(compare_dialog) is None, "empty search launched compare"
        assert visible_window(journal) is None, "empty search launched the journal"
        key("Return")
        close_result(journal)

        open_palette()
        search("compare", compare)
        before_pin = saved_settings()
        key("Shift_L", "Return")
        pin_button("Открепить")
        find(palette, heading, Atspi.Role.LABEL)
        wait_for(lambda: saved_settings() != before_pin, "pin written to settings.ini")
        # Restart without giving the application a chance to save on close.
        app.kill()
        assert app.wait(timeout=5) < 0
    finally:
        stop(app)

    app = start(binary, base, left, right)
    try:
        open_palette()
        find(palette, heading, Atspi.Role.LABEL)
        find(palette, compare, Atspi.Role.LABEL)
        pin_button("Открепить")
        # Down leaves the sole pinned result, Up selects it again.
        key("Down")
        pin_button("Закрепить")
        key("Up")
        pin_button("Открепить")
        search("journal", journal)
        wait_for(lambda: {heading, compare}.isdisjoint(labels()), "nonmatching pin hidden")
        key("Escape")
        wait_for(lambda: visible_window(palette) is None, "palette closed by Escape")
        assert visible_window(journal) is None, "Escape launched the journal"

        open_palette()
        search("compare", compare)
        pin_button("Открепить")
        before_unpin = saved_settings()
        key("Shift_L", "Return")
        pin_button("Закрепить")
        wait_for(lambda: heading not in labels(), "pinned group removed")
        wait_for(lambda: saved_settings() != before_unpin, "unpin written to settings.ini")
        key("Return")
        close_result(compare_dialog)

        focus(MAIN)
        click(MAIN, cell(left_file.name))
        click(MAIN, cell(right_file.name))
        open_palette()
        search("batch", batch)
        key("Return")
        focus(batch)
        wait_for(lambda: visible_window(palette) is None, "palette closed for batch rename")
        click(batch, find(batch, role=Atspi.Role.TEXT))
        key("Control_L", "a")
        x("type", "--", "renamed-[C][E]")
        button(batch, "Проверить имена")
        button(batch, "Переименовать")
        renamed = right / "renamed-001.txt"
        wait_for(renamed.exists, "palette batch rename on the right panel")
        assert renamed.read_bytes() == b"right fixture\n"
        assert not right_file.exists()
        assert left_file.read_bytes() == b"left fixture\n"
    finally:
        stop(app)


def workspace_flow(binary, base):
    left, right = base / "left", base / "right"
    project, server = left / "project", right / "server"
    for path, marker in [(left, "left-root"), (right, "right-root"),
                         (project, "project-file"), (server, "server-file")]:
        path.mkdir()
        (path / marker).touch()
    settings = base / "config/ar4yCommander/settings.ini"
    settings.parent.mkdir(parents=True)
    settings.write_text("[Options]\ntabs=true\n")
    title, saved = "Рабочие наборы", "Project_1"

    def open_manager():
        activate_action("manage-workspaces")
        focus(title)

    def open_saved():
        activate_action("open-workspace", f"[<{json.dumps(saved)}>]")

    app = start(binary, base, left, right)
    try:
        for marker, folder, new_marker in [
            ("left-root", project, "project-file"),
            ("right-root", server, "server-file"),
        ]:
            click(MAIN, cell(marker))
            key("Control_L", "t")
            find(MAIN, "×", Atspi.Role.PUSH_BUTTON, ready=True,
                 index=int(marker == "right-root"))
            navigate_from(marker, folder)
            cell(new_marker)
        open_manager()
        editor = find(title, "Название нового набора", Atspi.Role.TEXT)
        click(title, editor)
        x("type", "--", saved)
        button(title, "Сохранить")
        find(title, f"Набор «{saved}» сохранён.", Atspi.Role.LABEL)
        wait_for(lambda: "sets-v1=" in settings.read_text(), "workspace saved immediately")
        click(title, editor)
        x("type", "--", saved.lower())
        button(title, "Сохранить")
        find(title, "Набор с таким названием уже есть. Выберите его и нажмите «Заменить набор…».",
             Atspi.Role.LABEL)
        app.kill()
        assert app.wait(timeout=5) < 0
    finally:
        stop(app)

    app = start(binary, base, left, right)
    try:
        cell("left-root")
        cell("right-root")
        open_manager()
        find(title, f"Левая панель (2): {project}", Atspi.Role.LABEL)
        find(title, f"Правая панель (2): {server}", Atspi.Role.LABEL)
        button(title, "Открыть набор")
        find(MAIN, f"Открыт набор «{saved}».", Atspi.Role.LABEL)
        cell("project-file")
        cell("server-file")
        # The right pane was active when saved. Ctrl+W goes to its other
        # tab without altering the left pane or the saved snapshot.
        focus(MAIN)
        key("Control_L", "w")
        cell("right-root")
        cell("project-file")
        open_saved()
        cell("server-file")

        # Change both live panes, then make just one saved directory invalid.
        navigate_from("project-file", left)
        cell("left-root")
        navigate_from("server-file", right)
        cell("right-root")
        server.rename(right / "server-moved")
        open_saved()
        status_starts(f"Набор «{saved}» не открыт, панели не изменились. Правая панель:")
        cell("left-root")
        cell("right-root")
    finally:
        stop(app)


def linked_panels_flow(binary, base):
    left, right = base / "left", base / "right"
    for root, side in [(left, "left"), (right, "right")]:
        (root / "docs/nested").mkdir(parents=True)
        (root / f"{side}-root").touch()
        (root / "docs" / f"{side}-doc").touch()
        (root / "docs/nested" / f"{side}-nested").touch()
    for name in ("missing", "escape"):
        (left / name).mkdir()
        (left / name / f"{name}-file").touch()
    outside = base / "outside"
    outside.mkdir()
    (outside / "must-not-open").touch()
    (right / "escape").symlink_to(outside, target_is_directory=True)
    toggle = "Связать навигацию панелей"

    def check_link_state(pressed):
        link = find(MAIN, toggle, Atspi.Role.TOGGLE_BUTTON)
        # GTK maps a toggle button's active state to AT-SPI PRESSED.
        wait_for(lambda: link.get_state_set().contains(Atspi.StateType.PRESSED) == pressed,
                 ("link button pressed", pressed))
        action = window_action_call("Describe", "link-panels")
        _, _, state = GLib.Variant.parse(None, action, None, None).unpack()[0]
        assert state == [pressed], action

    app = start(binary, base, left, right)
    try:
        cell("left-root")
        cell("right-root")
        check_link_state(False)
        click(MAIN, find(MAIN, toggle, Atspi.Role.TOGGLE_BUTTON, ready=True))
        status_starts("Навигация связана.")
        check_link_state(True)
        navigate_from("left-root", left / "docs")
        cell("left-doc")
        click(MAIN, cell("right-doc"))
        key("Alt_L", "Up")
        cell("right-root")
        cell("left-root")

        navigate_from("left-root", left / "missing")
        cell("missing-file")
        status_starts("Правая панель: не удалось открыть парную папку")
        cell("right-root")
        assert not (right / "missing").exists()
        # Still map from the original pair after a mismatch.
        navigate_from("missing-file", left / "docs/nested")
        cell("left-nested")
        cell("right-nested")

        navigate_from("left-nested", left / "escape")
        cell("escape-file")
        status_starts("Правая панель: не удалось открыть парную папку")
        cell("right-nested")
        navigate_from("escape-file", base)
        status_starts("Связь выключена:")
        check_link_state(False)
        cell("right-nested")
    finally:
        stop(app)


if __name__ == "__main__":
    Atspi.set_timeout(1000, 1000)
    Atspi.init()
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        send_keys = base / "send-keys"
        sp.run(["cc", Path(__file__).with_name("send-x11-keys.c"), "-lX11", "-ldl",
                "-o", send_keys], check=True, timeout=20)
        for test in (file_flows, queue_flow, recovery_flow, panel_flows,
                     cross_volume_flow, preview_flow, command_palette_flow,
                     workspace_flow, linked_panels_flow):
            fixture = base / test.__name__
            fixture.mkdir()
            test(binary, fixture)
            print(f"{test.__name__}: passed", flush=True)
