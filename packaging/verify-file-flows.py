"""Exercise file operations on real GTK panels under Xvfb and an isolated D-Bus."""

import argparse
import errno
import json
import os
import re
import stat
import statistics
import struct
import subprocess as sp
import sys
import tempfile
import threading
import time
import zipfile
import zlib
from contextlib import contextmanager
from pathlib import Path

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, Gio, GLib

MAIN = "ar4yCommander"


def x(*args):
    return sp.check_output(("xdotool", *map(str, args)), text=True, timeout=5).strip()


def wait_for(check, description, *, interval=0.075, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            result = check()
            if result:
                return result
        except GLib.Error:
            # A dialog may close, invalidating a node during a tree walk.
            pass
        time.sleep(interval)
    raise AssertionError(f"Timed out: {description}")


def nodes(root):
    if root is not None:
        yield root
        for i in range(root.get_child_count()):
            yield from nodes(root.get_child_at_index(i))


def find(title, name=None, role=None, *, ready=False, focused=False, index=0, timeout=10, query_only=False):
    def match():
        windows = (
            node
            for node in nodes(Atspi.get_desktop(0))
            if node.get_role() in (Atspi.Role.FRAME, Atspi.Role.DIALOG)
            and node.get_name() == title
        )
        window = next(windows, None)
        if window is None:
            return None
        # Older GTK4 bridges expose VISIBLE without SHOWING on dialog
        # children and can repeat a button's caption in its accessible name.
        visibility = (Atspi.StateType.SHOWING if any(
            child.get_state_set().contains(Atspi.StateType.SHOWING)
            for child in (window.get_child_at_index(i) for i in range(window.get_child_count()))
            if child is not None
        ) else Atspi.StateType.VISIBLE)
        matches = (
            node
            for node in nodes(window)
            if (name is None or node.get_name() == name
                or role == Atspi.Role.PUSH_BUTTON and node.get_name() == f"{name} {name}")
            and (role is None or node.get_role() == role)
            and node.get_state_set().contains(visibility)
            and (not ready or node.get_state_set().contains(Atspi.StateType.SENSITIVE))
            and (not focused or node.get_state_set().contains(Atspi.StateType.FOCUSED))
        )
        for i, node in enumerate(matches):
            if i == index:
                return node
        return None

    if query_only:
        return match()
    return wait_for(match, (title, name, role, index), timeout=timeout)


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


def focus(title, *, attempts=4):
    last = None
    for attempt in range(attempts):
        try:
            target = window_id(title)
            x("windowfocus", "--sync", target)
            # Verify direct X11 input focus instead of the EWMH active window.
            # The latter is unavailable on CI's bare Xvfb without a window
            # manager, while getwindowfocus works in both environments.
            focused = x("getwindowfocus")
            if focused == target:
                return
            last = f"unexpected focused window: {focused} (wanted {target})"
        except (sp.CalledProcessError, sp.TimeoutExpired, AssertionError) as error:
            last = str(error)
        time.sleep(0.15 * (attempt + 1))
    raise AssertionError(f"Could not focus {title}: {last}")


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
    control = find(title, label, Atspi.Role.PUSH_BUTTON, ready=True)
    if visible_window(title) is None:
        focus(title)
    click(title, control)


def invoke(title, label):
    control = find(title, label, Atspi.Role.PUSH_BUTTON, ready=True)
    assert control.get_action_iface().do_action(0), label



def cell(name, index=0):
    return find(MAIN, name, Atspi.Role.TABLE_CELL, index=index)


def viewer_text(title, expected):
    find(MAIN, str(title), Atspi.Role.LABEL)
    view = find(MAIN, role=Atspi.Role.TEXT, focused=True)
    assert Atspi.Text.get_text(view, 0, -1) == expected, title


def close_viewer():
    button(MAIN, "Вернуться к панелям (Esc)")
    find(MAIN, "Левая панель", Atspi.Role.LABEL)


def key(*keys):
    sp.run([send_keys, *keys], check=True, timeout=5)


def open_journal():
    focus(MAIN)
    button(MAIN, "Настройки")
    menu = find(MAIN, "Настройки", Atspi.Role.MENU)
    items = [node for node in nodes(menu) if node.get_role() == Atspi.Role.MENU_ITEM]
    item = next((item for item in items if item.get_name() == "Журнал операций…"), None)
    if item is not None:
        assert item.get_action_iface().do_action(0)
    else:
        # Some GTK4 versions expose menu items but not their names.
        # Navigate from the first item; the journal is the sixth.
        key("Home")
        for _ in range(5):
            key("Down")
        key("Return")
    focus("Журнал операций")


def open_tabs(index):
    click(MAIN, find(MAIN, "Вкладки", Atspi.Role.PUSH_BUTTON, index=index))


def tab_button(label):
    # The popover has its own X11 surface. The accessible click needs
    # no translation from the coordinates of the main window.
    return find(MAIN, label, Atspi.Role.PUSH_BUTTON, ready=True)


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


def enter_address(destination):
    key("Control_L", "l")
    find(MAIN, "Путь к каталогу (Ctrl+L)", Atspi.Role.TEXT, focused=True)
    x("type", "--", destination)
    key("Return")


def navigate_from(marker, destination, *, new_tab=False):
    focus(MAIN)
    click(MAIN, cell(marker))
    if new_tab:
        key("Control_L", "t")
        cell(marker)
    enter_address(destination)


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


def context_popup():
    main_id = window_id(MAIN)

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

    return wait_for(popup, "context menu")


def assert_context_next_to(row, popup):
    row_y = point(MAIN, row)[1]
    top = int(popup["Y"])
    bottom = top + int(popup["HEIGHT"])
    # GTK may flip a popover above the row if there is no room below it.
    assert min(abs(top - row_y), abs(bottom - row_y)) <= 36, (row_y, popup)


def click_last_context_item(name):
    # On X11 GTK exposes the popover as a separate surface, without its
    # actions in AT-SPI. Click rather than scroll to catch a clipped last row.
    focus(MAIN)
    x("mousemove", *point(MAIN, cell(name)), "click", 3)
    rect = context_popup()
    x("mousemove", int(rect["X"]) + int(rect["WIDTH"]) // 2,
      int(rect["Y"]) + int(rect["HEIGHT"]) - 25, "click", 1)


def start(binary, base, left, right, *, chooser_cwd=False):
    runtime = base / "runtime"
    runtime.mkdir(mode=0o700, exist_ok=True)
    if chooser_cwd:
        # Start the chooser in the fixture directory, not in the host's
        # recent-file list. The keyfile backend is private to this profile.
        keyfile = base / "config/glib-2.0/settings/keyfile"
        keyfile.parent.mkdir(parents=True, exist_ok=True)
        keyfile.write_text("[org/gtk/gtk4/settings/file-chooser]\nstartup-mode='cwd'\n")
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
            **({"GSETTINGS_BACKEND": "keyfile"} if chooser_cwd else {}),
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
        viewer_text(f"{archive}! /{renamed.name}", "archive fixture\n")
        close_viewer()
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


def search_templates_flow(binary, base):
    left, right, target = (base / path for path in ("left", "right", "target"))
    for path in (left, right, target):
        path.mkdir()
    (left / "decoy.php").touch()
    matches = [target / "index.php", target / "script.PHP8"]
    for path in [*matches, target / "index.php.bak", target / "long.php88", target / "text.txt"]:
        path.touch()
    empty = [target / "folder.php", target / "empty"]
    for path in [*empty, target / "not-empty"]:
        path.mkdir()
    (target / "not-empty" / ".hidden").touch()
    title = "Поиск файлов"
    profile = base / "config" / "ar4yCommander" / "settings.ini"

    def field(name):
        return find(title, name, Atspi.Role.TEXT)

    def fill(name, value):
        assert field(name).get_editable_text_iface().set_text_contents(value)

    def text(name):
        entry = field(name)
        return Atspi.Text.get_text(entry, 0, Atspi.Text.get_character_count(entry))

    def tab(name):
        click(title, find(title, name, Atspi.Role.PAGE_TAB))

    def press(label):
        # Activate through AT-SPI: dialog button bounds can include a GTK margin.
        control = find(title, label, Atspi.Role.PUSH_BUTTON, ready=True)
        assert control.get_action_iface().do_action(0), label

    def open_dialog():
        focus(MAIN)
        click(MAIN, cell("decoy.php"))
        key("Alt_L", "F7")
        focus(title)
        fill("Папка поиска", str(target))

    def filter_catalog(value):
        entry = find(title, "Фильтр шаблонов PowerUser")
        assert entry.get_editable_text_iface().set_text_contents(value)

    def apply_preset(filter_text, preset):
        filter_catalog(filter_text)
        find(title, preset, Atspi.Role.LABEL)
        press("Применить шаблон")
        find(title, f"Применён шаблон «{preset}».", Atspi.Role.LABEL)
        root = text("Папка поиска")
        assert root == str(target), (root, target)

    def run_search(expected):
        press("Начать поиск")
        find(title, f"Найдено: {len(expected)}. Не прочитано: 0.", Atspi.Role.LABEL)
        for path in expected:
            find(title, str(path), Atspi.Role.LABEL)

    app = start(binary, base, left, right)
    try:
        open_dialog()
        fill("Текст или HEX", "criterion-that-cannot-match")
        tab("Шаблоны поиска")
        find(title, "Встроенные шаблоны PowerUser", Atspi.Role.LABEL)
        filter_catalog("missing-template-3805")
        find(title, "Нет подходящих шаблонов", Atspi.Role.LABEL)
        assert not find(title, "Применить шаблон", Atspi.Role.PUSH_BUTTON).get_state_set().contains(
            Atspi.StateType.SENSITIVE)
        apply_preset(".php?", "PHP")
        assert text("Имя файла или маска") == "*.php;*.php?"
        assert text("Текст или HEX") == ""
        run_search(matches)
        tab("Шаблоны поиска")
        fill("Имя шаблона", "PHP")  # The same title is allowed for a personal copy.
        press("Сохранить")
        wait_for(lambda: profile.exists() and "[Search UEhQ]" in profile.read_text(encoding="utf-8"),
                 "saved personal PHP template")
        assert profile.read_text(encoding="utf-8").count("[Search ") == 1
    finally:
        stop(app)

    app = start(binary, base, left, right)
    try:
        open_dialog()
        tab("Шаблоны поиска")
        apply_preset("пустой каталог", "Пустой каталог")
        run_search(empty)
        tab("Шаблоны поиска")
        press("Загрузить")
        find(title, "Загружен шаблон «PHP».", Atspi.Role.LABEL)
        run_search(matches)  # The old empty-directory filter must not remain set.
        tab("Шаблоны поиска")
        press("Удалить")
        find(title, "Личный шаблон удалён.", Atspi.Role.LABEL)
        assert "[Search " not in profile.read_text(encoding="utf-8")
        apply_preset("Программирование PHP", "PHP")
        run_search(matches)  # Deleting a personal copy must not delete the built-in.
    finally:
        stop(app)


def search_results_flow(binary, base):
    left, right, many, small = (base / name for name in ("left", "right", "many", "small"))
    for folder in (left, right, many, small):
        folder.mkdir()
    (left / "original-panel.txt").touch()
    nested = small / "nested"
    nested.mkdir()
    first, second = small / "alpha.txt", nested / "ёж\\file.txt"
    for path in (first, second):
        path.touch()
    for i in range(10_000):
        (many / f"match-{i:05d}.txt").touch()

    title = "Поиск файлов"

    def fill(name, value):
        entry = find(title, name, Atspi.Role.TEXT)
        assert entry.get_editable_text_iface().set_text_contents(value)

    def result(path):
        return find(title, str(path).replace("\\", "\\\\"), Atspi.Role.LABEL)

    def search(folder, count):
        fill("Папка поиска", str(folder))
        invoke(title, "Начать поиск")
        find(title, f"Найдено: {count}. Не прочитано: 0.", Atspi.Role.LABEL)

    app = start(binary, base, left, right)
    try:
        click(MAIN, cell("original-panel.txt"))
        key("Alt_L", "F7")
        focus(title)
        fill("Имя файла или маска", "*.txt")
        search(many, 10_000)
        click(title, result(many / "match-00000.txt"))
        key("Control_L", "End")
        result(many / "match-09999.txt")
        find(title, "Скопировать пути", Atspi.Role.PUSH_BUTTON, ready=True)

        search(small, 2)
        copy = find(title, "Скопировать пути", Atspi.Role.PUSH_BUTTON)
        assert not copy.get_state_set().contains(Atspi.StateType.SENSITIVE)
        click(title, result(first))
        x("keydown", "Control_L")
        try:
            click(title, result(second))
        finally:
            x("keyup", "Control_L")
        open_tab = "Открыть в новой вкладке"
        assert not find(title, open_tab, Atspi.Role.PUSH_BUTTON).get_state_set().contains(
            Atspi.StateType.SENSITIVE
        )
        invoke(title, "Скопировать пути")

        def clipboard():
            reply = sp.run(["xclip", "-selection", "clipboard", "-target", "UTF8_STRING", "-out"],
                           capture_output=True, timeout=5, check=False)
            return reply.stdout if reply.returncode == 0 else None

        copied = wait_for(clipboard, "search results in the clipboard")
        assert copied == f"{first}\n{second}".encode()
        click(title, result(second))
        invoke(title, open_tab)
        wait_for(lambda: not visible_window(title), "closed result dialog")
        revealed = cell(second.name.replace("\\", "\\\\"))
        assert revealed.get_state_set().contains(Atspi.StateType.SELECTED)
        open_tabs(0)
        original_tab = tab_button(left.name)
        assert original_tab.get_action_iface().do_action(0)
        cell("original-panel.txt")
    finally:
        stop(app)


def seed_waiting_copy(base, source, target):
    state = base / "state" / "ar4ycommander"
    state.mkdir(mode=0o700, parents=True)
    queue = state / "copy-queue.json"
    # The v1 format is still read by the application.
    src, dst = source.stat(), target.stat()
    ctime, nsec = divmod(src.st_ctime_ns, 1_000_000_000)
    queue.write_text(json.dumps([1, [[list(os.fsencode(target)), [dst.st_dev, dst.st_ino],
                                    False, None, [[list(os.fsencode(source)),
                                                   [src.st_dev, src.st_ino, ctime, nsec]]]]]]))
    return queue


def queue_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    old, new = left / "waiting.txt", left / "added.txt"
    old.write_bytes(b"waiting job\n")
    new.write_bytes(b"added job\n")
    # Add another copy in the UI, then restart before either runs.
    queue = seed_waiting_copy(base, old, right)
    app = start(binary, base, left, right)
    try:
        find(MAIN, "Продолжить", Atspi.Role.PUSH_BUTTON)
        title = f"Копировать — {new.name}?"
        row_dialog(new.name, title, "F5")
        focus(title)
        key("F2")
        wait_for(lambda: len(json.loads(queue.read_text())[1]) == 2, "saved copy from F5")
        find(MAIN, "В очереди: 2", Atspi.Role.PUSH_BUTTON)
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


@contextmanager
def block_queue_replace(queue):
    # Make atomic rename fail without relying on permissions or root access.
    saved = queue.with_name("saved-queue.json")
    queue.rename(saved)
    queue.mkdir()
    try:
        yield saved
    finally:
        queue.rmdir()
        saved.rename(queue)


def queue_write_failure_flow(binary, base, *, block=block_queue_replace, error=errno.EISDIR):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    old, new = left / "waiting.txt", left / "not-saved.txt"
    old.write_bytes(b"already committed")
    new.write_bytes(b"must not be copied")
    queue = seed_waiting_copy(base, old, right)

    def attempt_copy(detail):
        title = f"Копировать — {new.name}?"
        row_dialog(new.name, title, "F5")
        invoke(title, "Копировать")

        def error_label():
            return next((node for node in nodes(Atspi.get_desktop(0))
                         if node.get_role() == Atspi.Role.LABEL
                         and node.get_name() == "Не удалось сохранить очередь"), None)

        warning = wait_for(error_label, "queue write error")
        dialog = warning.get_parent()
        while dialog.get_role() not in (Atspi.Role.DIALOG, Atspi.Role.FRAME):
            dialog = dialog.get_parent()
        assert any(detail in node.get_name() for node in nodes(dialog))
        close = next(node for node in nodes(dialog) if node.get_role() == Atspi.Role.PUSH_BUTTON)
        assert close.get_action_iface().do_action(0)
        wait_for(lambda: error_label() is None, "closed queue write error")
        assert not (right / new.name).exists()

    detail = os.strerror(error)
    app = start(binary, base, left, right)
    try:
        snapshot = queue.read_bytes()
        with block(queue) as old_snapshot:
            attempt_copy(detail)
            assert old_snapshot.read_bytes() == snapshot
        find(MAIN, "В очереди: 1", Atspi.Role.PUSH_BUTTON)
        focus(MAIN)
        key("Control_L", "q")
        assert app.wait(timeout=5) == 0
    finally:
        stop(app)
    app = start(binary, base, left, right)
    try:
        invoke(MAIN, "Продолжить")
        wait_for(lambda: json.loads(queue.read_text()) == [2, [], None], "flushed existing job")
        assert (right / old.name).read_bytes() == old.read_bytes()
        assert not (right / new.name).exists()
        # An idle FIFO must not run a copy whose first commit failed, either.
        snapshot = queue.read_bytes()
        with block(queue) as old_snapshot:
            attempt_copy(detail)
            assert old_snapshot.read_bytes() == snapshot
        assert set(right.iterdir()) == {right / old.name}
    finally:
        stop(app)


def copy_until_conflict(first, second, third):
    click(MAIN, cell(first.name))
    x("keydown", "Control_L")
    try:
        click(MAIN, cell(second.name))
        click(MAIN, cell(third.name))
    finally:
        x("keyup", "Control_L")
    key("F5")
    invoke("Копировать — объектов: 3?", "Копировать")
    focus("Конфликт копирования")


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
        copy_until_conflict(first, second, third)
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
        find(MAIN, "В очереди: 1", Atspi.Role.PUSH_BUTTON)
        open_journal()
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


def queue_cancel_conflict_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    first, second, third = (left / name for name in ("first.txt", "second.txt", "third.txt"))
    first.write_bytes(b"finished before conflict")
    second.write_bytes(b"do not overwrite")
    third.write_bytes(b"cancel the rest")
    existing = right / second.name
    existing.write_bytes(b"original")
    journal = base / "state" / "ar4ycommander"
    app = start(binary, base, left, right)
    try:
        copy_until_conflict(first, second, third)
        invoke("Конфликт копирования", "Отменить задание")
        status_starts("Отменено. Завершено: 1.")
        assert json.loads((journal / "copy-queue.json").read_text()) == [2, [], None]
        assert not list(journal.glob("operation-*.json"))
        assert (right / first.name).read_bytes() == first.read_bytes()
        assert existing.read_bytes() == b"original"
        assert not (right / third.name).exists()
        focus(MAIN)
        key("Control_L", "q")
        assert app.wait(timeout=5) == 0
    finally:
        stop(app)
    app = start(binary, base, left, right)
    try:
        cell(third.name)
        assert not any(node.get_name() == "Продолжить" for node in nodes(find(MAIN, MAIN)))
        assert set(right.iterdir()) == {right / first.name, existing}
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
        window_id(title)
        find(title, role=Atspi.Role.LABEL, name="Скопировать файлы?")
        focus(title)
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
    content = "Привет!\nleft fixture\n"
    (left / text).write_text(content, encoding="utf-8")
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
    retired = "Панель предпросмотра"

    def old_panel_visible():
        return any(node.get_name() == retired and
                   node.get_state_set().contains(Atspi.StateType.SHOWING)
                   for node in nodes(find(MAIN, MAIN, Atspi.Role.FRAME)))

    app = start(binary, base, left, right)
    try:
        click(MAIN, cell(text))
        key("Control_L", "p")
        wait_for(lambda: not old_panel_visible(), "inline preview remains retired")

        key("F3")
        viewer_text(left / text, content)
        key("Control_L", "f")
        find(MAIN, "Закрыть поиск (Esc)", Atspi.Role.PUSH_BUTTON, ready=True)
        x("type", "fixture")
        find(MAIN, "Строка 2", Atspi.Role.LABEL)
        key("Escape")
        viewer_text(left / text, content)
        key("Control_L", "equal")
        find(MAIN, "120%", Atspi.Role.PUSH_BUTTON)
        key("Control_L", "0")
        find(MAIN, "100%", Atspi.Role.PUSH_BUTTON)
        key("Escape")
        cell(text)

        # Reopen immediately, without moving the cursor or changing focus.
        # GTK can still have a pending layout pass for the previous document.
        key("F3")
        viewer_text(left / text, content)
        key("Escape")
        cell(text)
        key("Insert")
        find(MAIN, "Выбрано: 0 из 5 · Курсор: " + image)
        key("F3")
        find(MAIN, str(left / image), Atspi.Role.LABEL)
        find(MAIN, "96 × 48  ·  Ctrl+− / Ctrl++", Atspi.Role.LABEL)
        key("Control_L", "w")
        find(MAIN, "Выбрано: 0 из 5 · Курсор: " + image)
        key("Down")
        key("Down")
        find(MAIN, "Выбрано: 0 из 5 · Курсор: " + long_line)
        click(MAIN, cell(text))
        click(MAIN, cell("right.txt"))
        key("Tab")
        key("Home")
        key("Control_L", "Down")
        key("space")
        assert cell(text).get_state_set().contains(Atspi.StateType.SELECTED)
        key("Tab")
        cell("right.txt")
    finally:
        stop(app)


def html_preview_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    page, target = left / "page.html", left / "next.txt"
    source = (
        '<h1>Документ</h1><p>Текст &amp; <b>ссылки</b></p>'
        '<a href="next.txt">Далее</a> <a href="#end">В конец</a> '
        '<a href="https://example.org/">Сайт</a>'
        + "<p>Строка</p>" * 80 + '<h2 id="end">Конец</h2>'
    )
    page.write_text(source, encoding="utf-8")
    target.write_text("По ссылке\n", encoding="utf-8")

    def rendered(*, anchor=None):
        find(MAIN, str(page), Atspi.Role.LABEL)
        find(MAIN, "HTML  ·  Просмотр  ·  Ctrl+F", Atspi.Role.LABEL)
        view = find(MAIN, role=Atspi.Role.TEXT, focused=True)
        text = Atspi.Text.get_text(view, 0, -1)
        assert "Текст & ссылки" in text and "<b>" not in text
        # GTK can move the caret while leaving the destination off screen.
        scroll = find(MAIN, role=Atspi.Role.SCROLL_BAR).get_value_iface()
        if anchor is None:
            wait_for(lambda: scroll.get_current_value() == 0, "top of HTML page visible")
            return
        offset = Atspi.Text.get_caret_offset(view)
        assert offset == text.index(anchor), (offset, anchor)
        height = view.get_component_iface().get_extents(Atspi.CoordType.WINDOW).height
        wait_for(lambda: 0 < scroll.get_maximum_value() - height <= scroll.get_current_value() + 1,
                 "last HTML heading visible")

    app = start(binary, base, left, right)
    try:
        click(MAIN, cell(page.name))
        key("F3")
        rendered()
        key("Control_L", "u")
        viewer_text(page, source)
        key("Control_L", "u")
        rendered()
        key("Tab")
        find(MAIN, target.name, Atspi.Role.LABEL)
        key("Return")
        viewer_text(target, "По ссылке\n")
        key("Alt_L", "Left")
        rendered()
        key("Alt_L", "Right")
        viewer_text(target, "По ссылке\n")
        key("Alt_L", "Left")
        rendered()
        key("Tab")
        key("Tab")
        find(MAIN, "#end", Atspi.Role.LABEL)
        key("Return")
        rendered(anchor="Конец")
        key("Alt_L", "Left")
        rendered()
        key("Alt_L", "Right")
        rendered(anchor="Конец")
        key("Alt_L", "Left")
        rendered()
        for _ in range(3):
            key("Tab")
        find(MAIN, "https://example.org/", Atspi.Role.LABEL)
        key("Return")
        title = "Открыть ссылку в браузере?"
        focus(title)
        button(title, "Отмена")
        wait_for(lambda: not visible_window(title), "browser prompt closed")
        focus(MAIN)
        # Exit while GTK is still animating the jump to the last heading.
        key("Alt_L", "Right")
        find(MAIN, "HTML  ·  Просмотр  ·  Ctrl+F", Atspi.Role.LABEL)
        key("Escape")
        cell(page.name)
    finally:
        stop(app)


PALETTE = "Палитра команд"
PALETTE_EMPTY = "Совпадений нет. Попробуйте другое название или часть пути."


def open_palette():
    focus(MAIN)
    key("Control_L", "k")
    focus(PALETTE)
    entry = find(PALETTE, "Поиск команд и папок", Atspi.Role.TEXT)
    wait_for(lambda: entry.get_state_set().contains(Atspi.StateType.FOCUSED),
             "palette search focused on open")


def command_palette_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    left_file, right_file = left / "left-only.txt", right / "right-only.txt"
    left_file.write_bytes(b"left fixture\n")
    right_file.write_bytes(b"right fixture\n")
    settings = base / "config" / "ar4yCommander" / "settings.ini"
    palette = PALETTE
    heading = "Закреплённые"
    compare, compare_dialog = "Сравнить папки", "Сравнение папок"
    journal = "Журнал операций"
    batch = "Групповое переименование"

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
        search("no-matching-command-9274", PALETTE_EMPTY)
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


def command_palette_navigation_flow(binary, base):
    left, right = base / "left", base / "right"
    tab = left / "Project Blue"
    favorite = left / "Favorite Lab"
    missing = left / "Removed Saved"
    unvisited = left / "Unvisited Input"
    history = right / "History Vault"
    for path, marker in [
        (left, "left-home.txt"), (right, "right-home.txt"), (tab, "blue.txt"),
        (favorite, "favorite.txt"), (history, "history.txt"), (unvisited, "unvisited.txt"),
    ]:
        path.mkdir()
        (path / marker).touch()
    settings = base / "config/ar4yCommander/settings.ini"
    settings.parent.mkdir(parents=True)
    settings.write_text(
        "[Options]\ntabs=true\nremember-history=true\n"
        f"[Favorites]\n0={favorite.as_uri()}\n1={missing.as_uri()}\n"
        f"[Right history]\n0={history.as_uri()}\n"
        "[Network favorite 0]\nname=QA NAS\nroot=sftp://server.invalid/\n"
        "last=sftp://server.invalid/Public%20Share\n",
        encoding="utf-8",
    )

    def lookup(query, label, source):
        open_palette()
        x("type", "--", query)
        find(PALETTE, label, Atspi.Role.LABEL)
        find(PALETTE, source, Atspi.Role.LABEL)
        find(PALETTE, "Перейти", Atspi.Role.PUSH_BUTTON, ready=True)

    def closed():
        wait_for(lambda: visible_window(PALETTE) is None, "navigation palette closed")

    app = start(binary, base, left, right)
    try:
        navigate_from("left-home.txt", tab, new_tab=True)
        cell("blue.txt")
        open_tabs(0)
        tab_button("Закрыть вкладку")
        assert tab_button(left.name).get_action_iface().do_action(0)
        cell("left-home.txt")
        click(MAIN, cell("right-home.txt"))

        lookup("PROJECT BLUE", tab.name, "Левая панель, вкладка 2")
        find(PALETTE, str(tab), Atspi.Role.LABEL)
        key("Shift_L", "Return")
        find(PALETTE, tab.name, Atspi.Role.LABEL)
        assert "[Command palette]" not in settings.read_text(encoding="utf-8")
        key("Return")
        closed()
        cell("blue.txt")
        cell("right-home.txt")

        lookup("FAVORITE LA", favorite.name, "Избранное")
        button(PALETTE, "Перейти")
        closed()
        cell("favorite.txt")
        cell("right-home.txt")

        # The previously active tab changed location, so Blue is now in history.
        lookup("project blue", tab.name, "История")
        key("Return")
        closed()
        cell("blue.txt")
        lookup("right vault", history.name, "История")
        key("Return")
        closed()
        cell("history.txt")
        cell("right-home.txt")

        lookup("QA NAS", "QA NAS", "Избранное")
        find(PALETTE, "sftp://server.invalid/Public Share", Atspi.Role.LABEL)
        key("Escape")
        closed()

        open_palette()
        x("type", "--", unvisited)
        find(PALETTE, PALETTE_EMPTY, Atspi.Role.LABEL)
        key("Return")
        find(PALETTE, PALETTE_EMPTY, Atspi.Role.LABEL)
        key("Escape")
        closed()

        lookup("REMOVED SAVED", missing.name, "Избранное")
        key("Return")
        closed()
        status_starts("Левая панель: не удалось открыть")
        cell("history.txt")
        cell("right-home.txt")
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
            navigate_from(marker, folder, new_tab=True)
            cell(new_marker)
            open_tabs(int(marker == "right-root"))
            tab_button("Закрыть вкладку")
            key("Escape")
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


def layout_navigation_flow(binary, base):
    left, right = base / "left", base / "right"
    (left / "parent/child").mkdir(parents=True)
    (right / "root").mkdir(parents=True)
    (left / "parent/child/leaf.txt").write_text("leaf\n")
    (left / "parent/step.txt").write_text("step\n")
    (right / "root/right.txt").write_text("right\n")

    app = start(binary, base, left, right)
    try:
        click(MAIN, cell("parent"))
        key("Return")
        click(MAIN, cell("child"))
        key("Return")
        cell("leaf.txt")
        right_up = "На уровень выше (Alt+↑)"
        assert find(MAIN, right_up, Atspi.Role.PUSH_BUTTON, ready=True)
        # The up control is present and navigates from a nested directory.
        up_buttons = [node for node in nodes(find(MAIN, MAIN, Atspi.Role.FRAME))
                      if node.get_role() == Atspi.Role.PUSH_BUTTON
                      and node.get_name() == right_up]
        assert len(up_buttons) >= 2
        # Click the left pane's up control itself rather than relying only on
        # the keyboard shortcut. The first matching button belongs to the
        # left pane; the right pane follows it in the accessible tree.
        click(MAIN, find(MAIN, right_up, Atspi.Role.PUSH_BUTTON, index=0, ready=True))
        cell("child")
        click(MAIN, find(MAIN, right_up, Atspi.Role.PUSH_BUTTON, index=0, ready=True))
        cell("parent")

        # Opening and closing the terminal must restore the full-height panes.
        terminal_button = find(MAIN, "Встроенный терминал", Atspi.Role.PUSH_BUTTON, query_only=True)
        if terminal_button is None:
            button(MAIN, "Показать файловые команды")
            terminal_button = find(MAIN, "Встроенный терминал", Atspi.Role.PUSH_BUTTON, ready=True)
        click(MAIN, terminal_button)
        find(MAIN, "Закрыть терминал", Atspi.Role.PUSH_BUTTON, ready=True)
        button(MAIN, "Закрыть терминал")
        wait_for(lambda: not any(node.get_name() == "Закрыть терминал" and
                                  node.get_state_set().contains(Atspi.StateType.SHOWING)
                                  for node in nodes(find(MAIN, MAIN, Atspi.Role.FRAME))),
                 "terminal closed")
        # After the drawer is hidden, the file panels remain available.
        cell("parent")
    finally:
        stop(app)


def filter_panel_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    for name in ("HIT-1.txt", "HIT-2.txt", "item.txt"):
        (left / name).touch()
    (right / "right.txt").touch()
    app = start(binary, base, left, right)
    try:
        find(MAIN, "Объектов: 3", Atspi.Role.LABEL)
        key("Control_L", "f")
        key("h")
        find(MAIN, "Объектов: 2", Atspi.Role.LABEL)
        cell("HIT-1.txt")
        key("x")
        find(MAIN, "В этой папке нет видимых объектов", Atspi.Role.LABEL)
        key("Control_L", "a")
        key("BackSpace")
        find(MAIN, "Объектов: 3", Atspi.Role.LABEL)
        cell("item.txt")

        key("h")
        click(MAIN, cell("HIT-1.txt"))
        key("Shift_L", "Down")
        find(MAIN, "Выбрано: 2 из 2", Atspi.Role.LABEL)
        replaced = left / "HIT-1.txt"
        replaced.rename(left / ".original")
        replaced.write_text("replacement")
        (left / "HIT-0.txt").touch()
        key("Control_L", "r")
        find(MAIN, "Выбрано: 1 из 3", Atspi.Role.LABEL)
        assert not cell("HIT-0.txt").get_state_set().contains(Atspi.StateType.SELECTED)
        assert not cell("HIT-1.txt").get_state_set().contains(Atspi.StateType.SELECTED)
        assert cell("HIT-2.txt").get_state_set().contains(Atspi.StateType.SELECTED)
    finally:
        stop(app)


def refresh_address_flow(binary, base):
    left, right, target = (base / name for name in ("left", "right", "target"))
    for folder in (left, right, target):
        folder.mkdir()
    for i in range(160):
        (left / f"item-{i:03}.txt").touch()
    (target / "destination-marker.txt").touch()
    profile = base / "config/ar4yCommander/settings.ini"
    profile.parent.mkdir(parents=True)
    profile.write_text("[Options]\ncomplete-paths=true\ncomplete-names=true\n")
    chosen = "item-070.txt"

    app = start(binary, base, left, right)
    try:
        click(MAIN, cell("item-000.txt"))
        x("key", "--repeat", 70, "--delay", 5, "Down")
        selected = cell(chosen)
        assert selected.get_state_set().contains(Atspi.StateType.SELECTED)
        key("Control_L", "l")
        address = find(MAIN, "Путь к каталогу (Ctrl+L)", Atspi.Role.TEXT)
        x("type", "--", target)
        key("Left")

        def draft():
            length = Atspi.Text.get_character_count(address)
            return Atspi.Text.get_text(address, 0, length), Atspi.Text.get_caret_offset(address)

        expected = str(target), len(str(target)) - 1
        wait_for(lambda: draft() == expected, "draft address and caret")
        before = point(MAIN, cell(chosen))[1]
        # A new first file shifts the selected row's index while its viewport
        # position should stay put. The file listing changes while editing.
        (left / "00-added.txt").touch()
        find(MAIN, "Выбрано: 1 из 161", Atspi.Role.LABEL)
        assert draft() == expected
        kept = cell(chosen)
        assert kept.get_state_set().contains(Atspi.StateType.SELECTED)
        assert abs(point(MAIN, kept)[1] - before) < 8
        key("Return")
        cell("destination-marker.txt")
        assert draft()[0] == str(target)
    finally:
        stop(app)


def central_panel_flow(binary, base):
    left, right = base / "left", base / "right"
    folder, desktop = left / "folder", right / ".test-desktop"
    folder.mkdir(parents=True)
    desktop.mkdir(parents=True)
    payload = b"central panel fixture\n"
    (left / "chosen.txt").write_bytes(payload)
    (right / "right-marker.txt").touch()
    (folder / "child-marker.txt").touch()
    profile = base / "config"
    profile.mkdir()
    (profile / "user-dirs.dirs").write_text('XDG_DESKTOP_DIR="$HOME/.test-desktop"\n')
    settings = profile / "ar4yCommander" / "settings.ini"
    settings.parent.mkdir()
    settings.write_text("[Options]\ndrives=true\ndual-drives=true\n")

    places = "Показать файловые команды"
    tools = "Показать быстрые переходы"
    preferences = "Внешний вид — ar4yCommander"
    parent_label = "Показывать «На уровень выше» (..) в списке файлов"
    journal = "Журнал операций"

    def width(caption):
        control = find(MAIN, caption, Atspi.Role.PUSH_BUTTON)
        return control.get_component_iface().get_extents(Atspi.CoordType.WINDOW).width

    def visible_cells(name):
        return [
            node
            for node in nodes(find(MAIN, MAIN, Atspi.Role.FRAME))
            if node.get_role() == Atspi.Role.TABLE_CELL
            and node.get_name() == name
            and node.get_state_set().contains(Atspi.StateType.VISIBLE)
        ]

    def activate_cell(name):
        x("mousemove", *point(MAIN, cell(name)), "click", "--repeat", 2, "1")

    app = start(binary, base, left, right)
    try:
        cell("chosen.txt")
        cell("right-marker.txt")
        for index in (0, 1):
            disk = find(MAIN, "/", Atspi.Role.PUSH_BUTTON, index=index)
            height = disk.get_component_iface().get_extents(Atspi.CoordType.WINDOW).height
            assert 0 < height <= 26, height
        power = find(MAIN, "Питание и сеть", Atspi.Role.PUSH_BUTTON)
        settings_button = find(MAIN, "Настройки", Atspi.Role.PUSH_BUTTON)
        assert abs(point(MAIN, power)[1] - point(MAIN, settings_button)[1]) <= 4
        assert not visible_cells("..")
        assert not any(
            node.get_name() == journal and node.get_role() == Atspi.Role.PUSH_BUTTON
            for node in nodes(find(MAIN, MAIN, Atspi.Role.FRAME))
        )
        original = width(places)
        open_journal()
        find(journal, "Записей пока нет.", Atspi.Role.LABEL)
        button(journal, "Закрыть")
        wait_for(lambda: visible_window(journal) is None, "closed empty journal")

        activate_action("appearance-settings")
        focus(preferences)
        find(preferences, "Рабочая область", Atspi.Role.LABEL)
        parent = backup_option(preferences, parent_label)
        click(preferences, parent)
        backup_option(preferences, parent_label, checked=True)
        spinner = find(preferences, "Ширина центральной панели, пиксели", Atspi.Role.SPIN_BUTTON)
        value = spinner.get_value_iface()
        assert value.get_current_value() == 44
        assert value.set_current_value(76)
        x("mousemove", *point(preferences, find(preferences, "Ширина центральной панели, пкс")),
          "click", "--repeat", 7, "5")
        button(preferences, "Применить")
        wait_for(lambda: visible_window(preferences) is None, "preferences applied")

        wide = original + 32
        wait_for(lambda: width(places) == wide, "wider central panel")
        button(MAIN, places)
        assert width(tools) == wide
        find(MAIN, "Объектов: 2", Atspi.Role.LABEL)
        click(MAIN, cell("chosen.txt"))
        key("Control_L", "a")
        find(MAIN, "Выбрано: 2 из 2", Atspi.Role.LABEL)
        parent_row = cell("..").get_parent()
        assert not parent_row.get_state_set().contains(Atspi.StateType.SELECTED)
        activate_cell("folder")
        cell("child-marker.txt")
        activate_cell("..")
        cell("chosen.txt")
        activate_cell("folder")
        click(MAIN, cell("child-marker.txt"))
        key("Home")
        key("Return")
        cell("chosen.txt")

        click(MAIN, cell("chosen.txt"))
        (left / "00-new.txt").touch()
        button(MAIN, "Обновить активную панель с сохранением выделения")
        cell("00-new.txt")
        find(MAIN, "Выбрано: 1 из 3", Atspi.Role.LABEL)
        button(MAIN, "Показать контекстное меню")
        assert_context_next_to(cell("chosen.txt"), context_popup())
        key("Escape")
        invoke(MAIN, "Копировать в буфер обмена")
        find(MAIN, "Объектов в буфере обмена: 1", Atspi.Role.LABEL)
        click(MAIN, cell("right-marker.txt"))
        invoke(MAIN, "Вставить из буфера обмена")
        button("Скопировать файлы?", "Скопировать")
        copied = right / "chosen.txt"
        wait_for(copied.exists, "pasted the retained selection")
        assert copied.read_bytes() == payload

        click(MAIN, cell("right-marker.txt"))
        key("Shift_L", "F10")
        assert_context_next_to(cell("right-marker.txt"), context_popup())
        key("Escape")

        click(MAIN, cell("chosen.txt"))
        button(MAIN, "Упаковать…")
        enter("Упаковать: укажите имя с .tar.gz или .zip", "from-rail.zip")
        archive = right / "from-rail.zip"
        cell(archive.name)
        click(MAIN, cell(archive.name))
        button(MAIN, "Распаковать…")
        enter("Распаковать в новую папку", "from-rail")
        result = left / "from-rail" / "chosen.txt"
        wait_for(result.exists, "archive extracted using the central panel")
        assert result.read_bytes() == payload

        invoke(MAIN, "Файловая полка…")
        button("Файловая полка", "Закрыть")
        click(MAIN, cell(folder.name))
        invoke(MAIN, "Создать ярлык папки на рабочем столе")
        find(MAIN, "Ярлык папки создан на рабочем столе.", Atspi.Role.LABEL)
        assert (desktop / folder.name).readlink() == folder

        navigate_from(folder.name, "/")
        address = find(MAIN, "Путь к каталогу (Ctrl+L)", Atspi.Role.TEXT)
        assert Atspi.Text.get_text(
            address, 0, Atspi.Text.get_character_count(address)
        ) == "/"
        assert len(visible_cells("..")) == 1  # Only the right panel has a parent.
        button(MAIN, tools)
        assert width(places) == wide
    finally:
        stop(app)

    # Scrolling away from a selected item must not leave the menu anchored
    # to the wrong row (or to the bottom of the file view).
    for index in range(96):
        (left / f"row-{index:03}.txt").touch()
    app = start(binary, base, left, right)
    try:
        cell("right-marker.txt")
        assert width(places) == wide
        cell("..")
        selected = cell(folder.name)
        click(MAIN, selected)
        wait_for(lambda: selected.get_state_set().contains(Atspi.StateType.SELECTED),
                 "selected the folder before scrolling")
        button(MAIN, places)
        x("mousemove", *point(MAIN, selected), "click", "--repeat", 20, "5")
        wait_for(lambda: not visible_cells(folder.name), "selected folder scrolled out of view")
        button(MAIN, "Показать контекстное меню")
        popup = context_popup()
        restored = cell(folder.name)
        assert restored.get_state_set().contains(Atspi.StateType.SELECTED)
        assert_context_next_to(restored, popup)
        key("Escape")
    finally:
        stop(app)


def file_shelf_flow(binary, base):
    left, right = base / "left", base / "right"
    second_folder = left / "second-folder"
    second_folder.mkdir(parents=True)
    right.mkdir()
    first = left / "first.txt"
    second = second_folder / "second.txt"
    remove = second_folder / "remove-me.txt"
    existing = right / second.name
    for path, data in [(first, b"first original"), (second, b"second original"),
                       (remove, b"do not copy"), (existing, b"do not replace")]:
        path.write_bytes(data)
    title = "Файловая полка"
    confirmation = "Скопировать файлы с полки?"

    def add(path):
        focus(MAIN)
        row = cell(path.name)
        click(MAIN, row)
        wait_for(lambda: row.get_state_set().contains(Atspi.StateType.SELECTED), path.name)
        activate_action("file-shelf-add")
        find(MAIN, "Добавлено на полку: 1.", Atspi.Role.LABEL)

    app = start(binary, base, left, right)
    try:
        add(first)
        activate_action("file-shelf-add")
        find(MAIN, "Добавлено на полку: 0. Уже на полке: 1.", Atspi.Role.LABEL)
        # add() already focused the panel. A second click can open the file.
        enter_address(second_folder)
        cell(remove.name)
        add(second)
        add(remove)

        # The dialog opens under the pointer in Xvfb. Keep a row tooltip
        # from appearing over the next click while the dialog opens.
        x("mousemove", 0, 0)
        key("Control_L", "k")
        focus("Палитра команд")
        x("type", "--", "shelf")
        find("Палитра команд", title, Atspi.Role.LABEL)
        key("Return")
        focus(title)
        find(title, "Файлов на полке: 3", Atspi.Role.LABEL)
        find(title, str(left), Atspi.Role.LABEL)
        find(title, str(second_folder), Atspi.Role.LABEL)
        find(title, str(right), Atspi.Role.LABEL)
        click(title, find(title, remove.name, Atspi.Role.LABEL))
        button(title, "Убрать выбранные")
        find(title, "Файлов на полке: 2", Atspi.Role.LABEL)
        assert remove.read_bytes() == b"do not copy"

        button(title, "Копировать…")
        focus(confirmation)
        button(confirmation, "Отмена")
        wait_for(lambda: visible_window(confirmation) is None, "shelf confirmation cancelled")
        assert sorted(p.name for p in right.iterdir()) == [existing.name]
        assert not (base / "state/ar4ycommander/copy-queue.json").exists()

        activate_action("file-shelf")
        focus(title)
        find(title, "Файлов на полке: 2", Atspi.Role.LABEL)
        button(title, "Копировать…")
        button(confirmation, "Копировать")
        conflict = "Конфликт копирования"
        dialog = find(conflict, conflict)
        assert not any(node.get_name() == "Заменить" for node in nodes(dialog))
        button(conflict, "Сохранить обе копии")
        dest = right / "second (копия 1).txt"
        wait_for(dest.exists, "copy from shelf with conflict")
        assert dest.read_bytes() == second.read_bytes() == b"second original"
        assert (right / first.name).read_bytes() == first.read_bytes() == b"first original"
        assert existing.read_bytes() == b"do not replace"
        assert not (right / remove.name).exists()

        activate_action("file-shelf")
        focus(title)
        find(title, "Файлов на полке: 2", Atspi.Role.LABEL)
        button(title, "Очистить список")
        find(title, "Файлов на полке: 0", Atspi.Role.LABEL)
        find(title, "На полке пока нет файлов.", Atspi.Role.LABEL)
        find(title, "Файловая полка очищена. Файлы на диске не изменены.",
             Atspi.Role.LABEL)
        assert first.read_bytes() == b"first original"
        assert second.read_bytes() == b"second original"
        assert remove.read_bytes() == b"do not copy"
        button(title, "Закрыть")

        # The cleared list must stay empty while this application window lives.
        activate_action("file-shelf")
        focus(title)
        find(title, "Файлов на полке: 0", Atspi.Role.LABEL)
        clear = find(title, "Очистить список", Atspi.Role.PUSH_BUTTON)
        assert not clear.get_state_set().contains(Atspi.StateType.SENSITIVE)
        button(title, "Закрыть")
    finally:
        stop(app)


def rename_undo_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    first, second = left / "one.txt", left / "two.txt"
    first.write_bytes(b"one")
    second.write_bytes(b"two")
    renamed = left / "renamed.txt"
    confirmation = "Отменить операцию?"
    single = "Переименовать"
    batch = "Групповое переименование"
    palette = "Палитра команд"

    def wait_undo(enabled):
        expected = "((true," if enabled else "((false,"
        wait_for(lambda: window_action_call("Describe", "undo").startswith(expected),
                 f"undo enabled = {enabled}")

    app = start(binary, base, left, right)
    try:
        cell(first.name)
        wait_undo(False)
        row_dialog(first.name, single, "F2")
        enter(single, renamed.name)
        cell(renamed.name)
        wait_undo(True)
        assert not first.exists()
        assert renamed.read_bytes() == b"one"

        # Ctrl+Z while typing belongs to GTK's entry, not the file list.
        focus(MAIN)
        click(MAIN, cell(renamed.name))
        key("Control_L", "l")
        address = find(MAIN, "Путь к каталогу (Ctrl+L)", Atspi.Role.TEXT, focused=True)

        def address_value():
            return Atspi.Text.get_text(address, 0, Atspi.Text.get_character_count(address))

        key("End")
        key("x")
        wait_for(lambda: address_value() == str(left) + "x", "typed into address")
        key("Control_L", "z")
        wait_for(lambda: address_value() == str(left), "undo in address")
        assert visible_window(confirmation) is None

        activate_action("undo")
        focus(confirmation)
        button(confirmation, "Отмена")
        wait_for(lambda: visible_window(confirmation) is None, "declined undo")
        assert not first.exists() and renamed.read_bytes() == b"one"
        wait_undo(True)

        focus(MAIN)
        click(MAIN, cell(renamed.name))
        key("Control_L", "z")
        focus(confirmation)
        button(confirmation, "Отменить")
        cell(first.name)
        assert first.read_bytes() == b"one" and not renamed.exists()
        wait_undo(False)

        focus(MAIN)
        click(MAIN, cell(first.name))
        key("Shift_L", "Down")
        find(MAIN, "Выбрано: 2 из 2", Atspi.Role.LABEL)
        key("Control_L", "m")
        focus(batch)
        click(batch, find(batch, role=Atspi.Role.TEXT))
        key("Control_L", "a")
        x("type", "--", "batch-[N][E]")
        button(batch, "Проверить имена")
        button(batch, "Переименовать")
        new_first, new_second = left / "batch-one.txt", left / "batch-two.txt"
        cell(new_first.name)
        cell(new_second.name)
        assert not first.exists() and not second.exists()
        wait_undo(True)

        focus(MAIN)
        key("Control_L", "k")
        focus(palette)
        x("type", "--", "undo")
        find(palette, "Отменить операцию", Atspi.Role.LABEL)
        key("Return")
        focus(confirmation)
        button(confirmation, "Отменить")
        cell(first.name)
        cell(second.name)
        assert first.read_bytes() == b"one" and second.read_bytes() == b"two"
        assert not new_first.exists() and not new_second.exists()
        wait_undo(False)
    finally:
        stop(app)


def benchmark_large_panels(binary, base, repeats):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    sizes = (10_000, 25_000, 50_000)
    for size in sizes:
        folder = left / f"files-{size}"
        folder.mkdir()
        for i in range(size):
            prefix = "Z-HIT" if i % 1000 == 999 else "item"
            (folder / f"{prefix}-{i:05d}.txt").touch()

    app = start(binary, base, left, right)
    try:
        scroll = cell(f"files-{sizes[0]}")
        while scroll.get_role() != Atspi.Role.SCROLL_PANE:
            scroll = scroll.get_parent()
        pane = scroll.get_parent()

        def status():
            # The last (direct) child is the persistent panel status label.
            return pane.get_child_at_index(pane.get_child_count() - 1).get_name()

        def name_cell(index):
            # Only inspect the first few rows. GTK virtualizes the list, and a
            # tree walk would add variable accessibility overhead to the sample.
            table = scroll.get_child_at_index(0)
            rows = table.get_child_at_index(1)
            if index < rows.get_child_count():
                row = rows.get_child_at_index(index)
                if row and row.get_child_count():
                    return row.get_child_at_index(0)
            return None

        def first_is(name):
            node = name_cell(0)
            return node and node.get_name() == name and node.get_state_set().contains(
                Atspi.StateType.SHOWING
            )

        def elapsed(action, check, description):
            start_ns = time.perf_counter_ns()
            action()
            wait_for(check, description, interval=0.005, timeout=20)
            return (time.perf_counter_ns() - start_ns) / 1_000_000

        chosen = [f"item-{i:05d}.txt" for i in range(3)]
        address = next(node for node in nodes(pane)
                       if node.get_role() == Atspi.Role.TEXT and
                       node.get_name() == "Путь к каталогу (Ctrl+L)")

        def prepare_open(folder):
            focus(MAIN)
            click(MAIN, address)
            key("Control_L", "a")
            x("type", "--delay", 3, "--", folder)

        def filtered_rows():
            fourth = name_cell(3)
            return first_is("Z-HIT-00999.txt") and fourth and fourth.get_name() == "Z-HIT-03999.txt"

        def check_selection(expected, description):
            def matches():
                cells = [name_cell(i) for i in range(len(expected))]
                return [
                    (node.get_name(), node.get_state_set().contains(Atspi.StateType.SELECTED))
                    if node else None for node in cells
                ] == expected

            wait_for(matches, (description, expected), interval=0.005)

        print("files  open ms  filter ms  Ctrl+R ms  monitor ms  selection  filter count", flush=True)
        for size in sizes:
            folder = left / f"files-{size}"
            manual, automatic = folder / "00-manual.txt", folder / "00-auto.txt"
            measurements = []
            correct_filter_counts = 0
            for trial in range(repeats + 1):  # The first iteration is a warm-up.
                prepare_open(folder)
                try:
                    opened = elapsed(
                        lambda: key("Return"),
                        lambda: status() == f"Объектов: {size}" and first_is(chosen[0]),
                        f"directory open: {folder.name}, trial {trial}",
                    )
                except AssertionError:
                    node = name_cell(0)
                    print("Panel:", status(), "first row:", node and node.get_name(), flush=True)
                    raise
                key("Control_L", "f")
                find(MAIN, role=Atspi.Role.ENTRY)
                # A single key matches only the uppercase HIT prefix.
                filtered = elapsed(lambda: key("h"), filtered_rows, "filter results")
                filter_count_ok = status() == f"Объектов: {size // 1000}"
                # Clearing a restrictive filter can leave the list scrolled
                # to the former result. Reopen so the refresh starts at the top.
                key("Alt_L", "Up")
                cell(folder.name)
                prepare_open(folder)
                key("Return")
                wait_for(lambda: status() == f"Объектов: {size}" and first_is(chosen[0]),
                         "reopen after filter")
                click(MAIN, cell(chosen[0]))
                for _ in chosen[1:]:
                    key("Shift_L", "Down")
                selected = [(name, True) for name in chosen]
                check_selection(selected, "before refresh")
                manual.touch()
                manual_ms = elapsed(
                    lambda: key("Control_L", "r"),
                    lambda: status() == f"Выбрано: 3 из {size + 1}" and first_is(manual.name),
                    "Ctrl+R update and restored selection",
                )
                check_selection([(manual.name, False), *selected], "after Ctrl+R")
                # Let the monitor consume the event already handled manually.
                time.sleep(0.55)
                wait_for(lambda: status() == f"Выбрано: 3 из {size + 1}", "monitor idle")
                auto_ms = elapsed(
                    automatic.touch,
                    lambda: status() == f"Выбрано: 3 из {size + 2}" and first_is(automatic.name),
                    "automatic update and restored selection",
                )
                check_selection([(automatic.name, False), (manual.name, False), *selected],
                                "after automatic refresh")
                key("Alt_L", "Up")
                cell(folder.name)
                manual.unlink()
                automatic.unlink()
                if trial:
                    measurements.append((opened, filtered, manual_ms, auto_ms))
                    correct_filter_counts += filter_count_ok
            print(f"{size:5}", *(f"{statistics.median(column):8.1f}" for column in zip(*measurements)),
                  f"{repeats}/{repeats}", f"{correct_filter_counts}/{repeats}", flush=True)
    finally:
        stop(app)


def benchmark_search(binary, base, repeats):
    left, right, target = (base / name for name in ("left", "right", "targets"))
    for folder in (left, right, target):
        folder.mkdir()
    (left / "initial.txt").touch()
    for i in range(10_000):
        (target / f"match-{i:05d}.txt").touch()

    title = "Поиск файлов"
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)

    def rss(pid):
        with Path(f"/proc/{pid}/status").open() as status:
            return int(next(line for line in status if line.startswith("VmRSS:")).split()[1])

    measurements = []
    for trial in range(repeats + 1):
        app = start(binary, base, left, right)
        try:
            click(MAIN, cell("initial.txt"))
            key("Alt_L", "F7")
            focus(title)
            scope = find(title, "Папка поиска", Atspi.Role.TEXT)
            assert scope.get_editable_text_iface().set_text_contents(str(target))
            name = find(title, "Имя файла или маска", Atspi.Role.TEXT)
            assert name.get_editable_text_iface().set_text_contents("*.txt")
            status = find(title, "Двойной щелчок открывает папку результата.", Atspi.Role.LABEL)
            submit = find(title, "Начать поиск", Atspi.Role.PUSH_BUTTON, ready=True)
            initial_kib = rss(app.pid)
            done, ready = threading.Event(), threading.Event()
            delays, memory, errors = [], [], []

            def sample():
                while not done.is_set():
                    try:
                        t0 = time.perf_counter()
                        # The window action group replies on the GTK main loop.
                        # Old builds can spend tens of seconds building rows.
                        bus.call_sync("com.ar4y.Ar4yCommander", "/com/ar4y/Ar4yCommander/window/1",
                                      "org.gtk.Actions", "List", None, None,
                                      Gio.DBusCallFlags.NONE, 120_000, None)
                        delays.append((time.perf_counter() - t0) * 1000)
                        memory.append(rss(app.pid) - initial_kib)
                    except (GLib.Error, OSError, StopIteration) as error:
                        errors.append(error)
                        break
                    finally:
                        ready.set()
                    done.wait(0.01)

            probe = threading.Thread(target=sample)
            probe.start()

            def search_finished():
                # Do not walk the result list or reuse the cached idle label.
                status.clear_cache()
                return status.get_name() == "Найдено: 10000. Не прочитано: 0."

            try:
                assert ready.wait(6)
                del delays[:]
                del memory[:]
                assert submit.get_action_iface().do_action(0)
                try:
                    wait_for(search_finished, "10,000 search results", interval=0.01, timeout=100)
                except AssertionError:
                    print(f"Search status: {status.get_name()!r}", flush=True)
                    raise
                # Let rendering and the accessibility bridge apply the model.
                time.sleep(0.2)
            finally:
                done.set()
                probe.join()
            assert not errors, errors
            if trial:
                measurements.append((max(delays), max(memory) / 1024))
        finally:
            stop(app)

    delay, mib = (statistics.median(column) for column in zip(*measurements))
    print(f"10,000 results: median of {repeats} peak D-Bus replies {delay:.1f} ms; "
          f"median peak RSS increase {mib:.1f} MiB (AT-SPI enabled)", flush=True)


BACKUP_EXPORT = "Экспорт настроек"
BACKUP_IMPORT = "Импорт настроек"
BACKUP_PASSPHRASE = "a separate fixture passphrase"


def choose_backup_save_path(path):
    title = "Сохранить копию настроек"
    focus(title)
    key("Control_L", "l")
    key("Control_L", "a")
    x("type", "--", path)
    key("Return")
    wait_for(lambda: visible_window(title) is None, "backup file chooser closed")


def backup_option(title, name, *, checked=False, enabled=True):
    option = find(title, name, Atspi.Role.CHECK_BOX)
    state = option.get_state_set()
    assert state.contains(Atspi.StateType.CHECKED) == checked, name
    assert state.contains(Atspi.StateType.SENSITIVE) == enabled, name
    return option


def backup_export(path, *, passwords=False):
    activate_action("export-settings")
    focus(BACKUP_EXPORT)
    network = "Включить сетевые адреса"
    include = "Включить пароли избранных подключений"
    addresses = backup_option(BACKUP_EXPORT, network)
    backup_option(BACKUP_EXPORT, include, enabled=False)
    if passwords:
        click(BACKUP_EXPORT, addresses)
        click(BACKUP_EXPORT, backup_option(BACKUP_EXPORT, include))
    button(BACKUP_EXPORT, "Выбрать файл…")
    choose_backup_save_path(path)
    if passwords:
        title = "Защитить копию паролем"
        focus(title)
        x("type", "--", BACKUP_PASSPHRASE)
        key("Tab")
        x("type", "--", BACKUP_PASSPHRASE)
        key("Return")
    saved = "Зашифрованная копия сохранена" if passwords else "Копия настроек сохранена"
    find(BACKUP_EXPORT, saved, Atspi.Role.LABEL)
    if passwords:
        find(BACKUP_EXPORT, f"Паролей в копии: 2.\n{path}", Atspi.Role.LABEL)
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    button(BACKUP_EXPORT, "Готово")
    wait_for(lambda: visible_window(BACKUP_EXPORT) is None, "export result closed")


def backup_import(path, *, passphrase=None, vault=False):
    activate_action("import-settings")
    title = "Выбрать копию настроек"
    focus(title)
    try:
        item = find(title, path.name, timeout=1)
    except AssertionError:
        # GTK 4.8's GtkTreeView does not expose chooser rows to AT-SPI.
        # The location entry still accepts the path from the keyboard.
        key("Control_L", "l")
        key("Control_L", "a")
        x("type", "--", path)
        key("Return")
    else:
        click(title, item)
        button(title, "Открыть")
    wait_for(lambda: visible_window(title) is None, "backup file chooser closed")
    if passphrase is not None:
        title = "Открыть зашифрованную копию"
        focus(title)
        x("type", "--", passphrase)
        key("Return")
    focus(BACKUP_IMPORT)


def backup_profile(profile, data=None):
    settings = profile / "config/ar4yCommander/settings.ini"
    if data is not None:
        settings.parent.mkdir(parents=True)
        settings.write_text(data, encoding="utf-8")
    return settings


def backup_fixture(base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    (left / "backup-preview.txt").write_text("preview fixture", encoding="utf-8")
    return left, right


def sync_flow(binary, base):
    left, right = base / "left", base / "right"
    left.mkdir()
    right.mkdir()
    (left / "sync.txt").write_text("sync")
    app = start(binary, base, left, right)
    try:
        activate_action("synchronize")
        title = "Синхронизация папок"
        focus(title)
        button(title, "Синхронизировать")
        button("Подтверждение синхронизации", "В очередь")
        wait_for(lambda: (right / "sync.txt").exists(), "sync")
        activate_action("backup-directory")
        button("Создать резервную копию папки?", "Создать")
        wait_for(lambda: list(right.glob("Backup-*/left/sync.txt")), "snapshot")
    finally:
        stop(app)


def vault_flow(binary, base):
    left, right = backup_fixture(base)
    old, fresh = base / "old", base / "fresh"
    vault, archive = left / "nas.kdbx", left / "nas.ar4ybackup"
    initial_vault = left / "initial.kdbx"
    vault_master = "a separate fixture vault master"
    backup_profile(old, "[Network favorite 0]\nname=Test NAS\nroot=smb://nas.invalid/share/\n")
    app = start(binary, old, left, right, chooser_cwd=True)
    try:
        title = "Сетевые подключения"
        activate_action("network-favorites")
        focus(title)
        button(title, "Создать базу…")
        focus("Выберите базу KeePass")
        key("Control_L", "l")
        key("Control_L", "a")
        x("type", "--", initial_vault)
        key("Return")
        focus("Создать базу KeePass")
        button("Создать базу KeePass", "Выбрать базу…")
        focus("Выберите базу KeePass")
        key("Control_L", "l")
        key("Control_L", "a")
        x("type", "--", vault)
        key("Return")
        wait_for(lambda: visible_window("Выберите базу KeePass") is None,
                 "database chooser closed")
        find("Создать базу KeePass", f"База: {vault}", Atspi.Role.LABEL)
        click("Создать базу KeePass",
              find("Создать базу KeePass", "Мастер-пароль KeePass"))
        x("type", "--", vault_master)
        key("Tab")
        x("type", "--", vault_master)
        key("Return")
        find(title, "База создана. Нажмите «Применить KeePass».", Atspi.Role.LABEL, timeout=30)
        assert vault.exists() and not initial_vault.exists(), (
            vault.exists(), initial_vault.exists(), sorted(path.name for path in left.iterdir()))
        button(title, "Применить KeePass")
        find(title, "KeePass подключён. Мастер-пароль сохранён только в памяти.", Atspi.Role.LABEL)
        button(title, "Закрыть")
        activate_action("export-settings")
        focus(BACKUP_EXPORT)
        click(BACKUP_EXPORT, backup_option(BACKUP_EXPORT, "Включить сетевые адреса"))
        click(BACKUP_EXPORT, backup_option(BACKUP_EXPORT, "Включить всю базу KeePass, включая записи других приложений"))
        button(BACKUP_EXPORT, "Выбрать файл…")
        choose_backup_save_path(archive)
        focus("Защитить копию паролем")
        x("type", "--", BACKUP_PASSPHRASE)
        key("Tab")
        x("type", "--", BACKUP_PASSPHRASE)
        key("Return")
        find(BACKUP_EXPORT, "Зашифрованная копия сохранена", Atspi.Role.LABEL, timeout=30)
        original = vault.read_bytes()
        assert b"nas.invalid" not in archive.read_bytes()
    finally:
        stop(app)
    vault.unlink()
    fresh.mkdir()
    app = start(binary, fresh, left, right, chooser_cwd=True)
    try:
        backup_import(archive, passphrase=BACKUP_PASSPHRASE, vault=True)
        button(BACKUP_IMPORT, "Импортировать")
        find(BACKUP_IMPORT, "Настройки восстановлены", Atspi.Role.LABEL, timeout=30)
        restored = fresh / "data/ar4ycommander/passwords.kdbx"
        assert restored.read_bytes() == original
        config = backup_profile(fresh).read_text()
        assert str(restored) in config and "nas.invalid" in config
        assert BACKUP_PASSPHRASE not in config
    finally:
        stop(app)


def settings_backup_flow(binary, base):
    left, right = backup_fixture(base)
    profile, fresh, path = base / "profile", base / "fresh", left / "portable.ini"
    invalid = left / "invalid.ini"
    invalid.write_text("[Options]\nbad=1\n", encoding="utf-8")
    folder = {"tabs": [right.as_uri()], "selected": 0}
    workspaces = [{"name": "My portable workspace", "active": 0, "panes": [folder, folder]}]
    backup_profile(
        profile,
        "[Options]\nappearance=2\nremember-layout=false\n"
        "[Shortcuts]\nview=F9\n"
        f"[Favorites]\n0={right.as_uri()}\n"
        f"[Workspaces]\nsets-v1={json.dumps(workspaces)}\n"
        "[Commands]\n0=not-portable\n"
        "[Network favorite 0]\nname=Private\nroot=smb://unexported.invalid/share/\n",
    )

    def geometry():
        raw = x("getwindowgeometry", "--shell", window_id(MAIN))
        fields = dict(line.split("=", 1) for line in raw.splitlines())
        return int(fields["WIDTH"]), int(fields["HEIGHT"])

    preferences_title = "Внешний вид — ar4yCommander"
    chooser_title = "Цвет текста"
    custom_color = "#FFD692"
    neon_color = "#DCE8FF"

    def open_transparency(expected):
        activate_action("appearance-settings")
        slider = find(preferences_title, "Прозрачность окна", Atspi.Role.SLIDER, ready=True)
        value = slider.get_value_iface()
        assert (value.get_minimum_value(), value.get_maximum_value()) == (0, 90)
        assert value.get_current_value() == expected
        return slider, value

    def close_preferences(caption):
        button(preferences_title, caption)
        wait_for(lambda: visible_window(preferences_title) is None, "preferences closed")

    def select_theme(current, target, edge_key):
        focus(preferences_title)
        click(preferences_title, find(preferences_title, current, Atspi.Role.COMBO_BOX))
        key(edge_key)
        key("Return")
        find(preferences_title, target, Atspi.Role.COMBO_BOX)

    def check_color(expected, *, custom):
        picker = find(preferences_title, "Выбрать цвет текста", Atspi.Role.PUSH_BUTTON, ready=True)
        reset = find(preferences_title, "Цвет темы", Atspi.Role.PUSH_BUTTON)
        wait_for(lambda: picker.get_description() == expected, f"swatch is {expected}")
        assert reset.get_state_set().contains(Atspi.StateType.SENSITIVE) == custom
        return picker

    def choose_custom_color():
        focus(preferences_title)
        click(preferences_title, check_color(neon_color, custom=False))
        focus(chooser_title)
        click(chooser_title, find(chooser_title, "Add Color"))
        click(chooser_title, find(chooser_title, role=Atspi.Role.TEXT, ready=True))
        key("Control_L", "a")
        x("type", "--", custom_color)
        key("Return")
        if visible_window(chooser_title) is not None:
            button(chooser_title, "Select")
        wait_for(lambda: visible_window(chooser_title) is None, "color chooser closed")
        check_color(custom_color, custom=True)

    def check_shortcut():
        file = left / "backup-preview.txt"
        focus(MAIN)
        find(MAIN, "F9", Atspi.Role.LABEL)
        click(MAIN, find(MAIN, file.name))
        key("F9")
        viewer_text(file, "preview fixture")
        close_viewer()

    dimensions = (1010, 560)
    app = start(binary, profile, left, right, chooser_cwd=True)
    try:
        x("windowsize", "--sync", window_id(MAIN), *dimensions)
        wait_for(lambda: geometry() == dimensions, "custom backup window size")
        slider, value = open_transparency(0)
        check_color("#202A38", custom=False)
        select_theme("Нейтральная", "Неон", "End")
        choose_custom_color()
        select_theme("Неон", "Системная", "Home")
        check_color(custom_color, custom=True)
        focus(preferences_title)
        click(preferences_title, slider)
        key("End")
        wait_for(lambda: value.get_current_value() == 90, "maximum transparency preview")
        close_preferences("Отмена")
        slider, value = open_transparency(0)
        check_color("#202A38", custom=False)
        select_theme("Нейтральная", "Неон", "End")
        choose_custom_color()
        focus(preferences_title)
        click(preferences_title, slider)
        key("End")
        key("Left")
        wait_for(lambda: value.get_current_value() == 89, "one-percent transparency step")
        close_preferences("Применить")
        backup_export(path)
        text = path.read_text(encoding="utf-8")
        assert "not-portable" not in text and "unexported.invalid" not in text
        assert "version=1" in text
        config = GLib.KeyFile()
        config.load_from_file(str(path), GLib.KeyFileFlags.NONE)
        assert config.get_integer("Options", "appearance") == 4
        assert config.get_string("Options", "text-color") == custom_color
        assert config.get_integer("Options", "window-transparency") == 89
        # X11 and GTK may count client decorations differently. Verify the
        # imported size against the saved dimensions, not the external request.
        saved_size = tuple(config.get_integer("Session", key) for key in ("width", "height"))
        assert all(abs(value - expected) <= 24 for value, expected in zip(saved_size, dimensions)), saved_size
    finally:
        stop(app)

    settings = backup_profile(fresh)
    fresh.mkdir()
    app = start(binary, fresh, left, right, chooser_cwd=True)
    try:
        initial = settings.read_bytes() if settings.exists() else None
        backup_import(path)
        find(BACKUP_IMPORT, "Восстановить настройки из копии?", Atspi.Role.LABEL)
        button(BACKUP_IMPORT, "Отмена")
        wait_for(lambda: visible_window(BACKUP_IMPORT) is None, "cancelled import")
        assert (settings.read_bytes() if settings.exists() else None) == initial

        backup_import(path)
        button(BACKUP_IMPORT, "Импортировать")
        find(BACKUP_IMPORT, "Настройки восстановлены", Atspi.Role.LABEL)
        button(BACKUP_IMPORT, "Готово")
        imported = settings.read_text(encoding="utf-8")
        for expected in ["view=F9", "appearance=4", f"text-color={custom_color}", "window-transparency=89",
                         f"0={right.as_uri()}", "My portable workspace", "imported-layout=true"]:
            assert expected in imported, expected
        wait_for(lambda: all(abs(a - b) <= 24 for a, b in zip(geometry(), saved_size)),
                 "imported size in current window")
        open_transparency(89)
        find(preferences_title, "Неон", Atspi.Role.COMBO_BOX)
        check_color(custom_color, custom=True)
        button(preferences_title, "Цвет темы")
        check_color(neon_color, custom=False)
        close_preferences("Отмена")

        backup_import(invalid)
        find(BACKUP_IMPORT, "Не удалось прочитать копию", Atspi.Role.LABEL)
        button(BACKUP_IMPORT, "Готово")
        assert settings.read_text(encoding="utf-8") == imported
        check_shortcut()
    finally:
        stop(app)

    app = start(binary, fresh, left, right, chooser_cwd=True)
    try:
        wait_for(lambda: all(abs(a - b) <= 24 for a, b in zip(geometry(), saved_size)),
                 "imported size after restart")
        open_transparency(89)
        find(preferences_title, "Неон", Atspi.Role.COMBO_BOX)
        check_color(custom_color, custom=True)
        button(preferences_title, "Цвет темы")
        check_color(neon_color, custom=False)
        close_preferences("Применить")
        wait_for(lambda: "text-color=" not in settings.read_text(encoding="utf-8"),
                 "theme color restored in settings.ini")
        open_transparency(89)
        find(preferences_title, "Неон", Atspi.Role.COMBO_BOX)
        check_color(neon_color, custom=False)
        close_preferences("Отмена")
        check_shortcut()
    finally:
        stop(app)


def settings_keyring_flow(binary, base):
    left, right = backup_fixture(base)
    profile, fresh, path = base / "profile", base / "fresh", left / "portable.ar4ybackup"
    hostname = "sftp-fixture.invalid"
    share = "smb-fixture.invalid"
    schema = "org.gnome.keyring.NetworkPassword"
    sftp = {
        "xdg:schema": schema, "protocol": "sftp", "server": hostname,
        "authtype": "password", "user": "fixture", "port": "2222",
    }
    smb = {
        "xdg:schema": schema, "protocol": "smb", "server": share,
        "user": "fixture", "domain": "WORKGROUP",
    }
    key = dict(sftp, authtype="publickey", object="/fixture/.ssh/key")
    wrong_port = dict(sftp, port="22")
    other_schema = sftp | {"xdg:schema": "org.example.UnrelatedApplication"}
    session = dict(smb, user="session-fixture")
    originals = [(sftp, b"fixture only: sftp"), (smb, b"fixture only: smb")]
    ignored = [(key, b"fixture only: key"), (wrong_port, b"fixture only: other port"),
               (other_schema, b"fixture only: other application")]

    backup_profile(
        profile,
        "[Shortcuts]\nview=F9\n"
        f"[Network favorite 0]\nname=Secure\nroot=sftp://fixture@{hostname}:2222/\n"
        f"[Network favorite 1]\nname=Share\nroot=smb://{share}/public/\n",
    )

    def secret_tool(command, attributes, value=None, args=()):
        flat = [part for pair in attributes.items() for part in pair]
        return sp.run(["secret-tool", command, *args, *flat], input=value,
                      stdin=sp.DEVNULL if value is None else None, stdout=sp.PIPE,
                      check=command != "lookup", timeout=8)

    def lookup(attrs):
        result = secret_tool("lookup", attrs)
        if result.returncode == 0:
            return result.stdout
        assert result.returncode == 1
        return None

    daemon = sp.Popen(["gnome-keyring-daemon", "--foreground", "--unlock", "--components=secrets"],
                      stdin=sp.PIPE, stdout=sp.DEVNULL)
    try:
        daemon.stdin.write(b"disposable keyring fixture")
        daemon.stdin.close()
        # Wait for the process we spawned, without D-Bus activating a second instance.
        def started():
            if daemon.poll() is not None:
                raise AssertionError("fixture keyring exited")
            return "true" in sp.check_output(
                ["gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
                 "--object-path", "/org/freedesktop/DBus",
                 "--method", "org.freedesktop.DBus.NameHasOwner", "org.freedesktop.secrets"],
                text=True, timeout=5,
            )

        wait_for(started, "isolated Secret Service")
        for attrs, secret in [*originals, *ignored]:
            secret_tool("store", attrs, secret, ("--label=ar4yCommander test",))
        secret_tool("store", session, b"fixture only: session",
                    ("--label=ar4yCommander session test", "--collection=session"))

        app = start(binary, profile, left, right, chooser_cwd=True)
        try:
            backup_export(path, passwords=True)
            encrypted = path.read_bytes()
            assert encrypted.startswith(b"ar4yCommander encrypted backup 1\n")
            for value in [hostname.encode(), BACKUP_PASSPHRASE.encode(), b"fixture only:", b"[Shortcuts]"]:
                assert value not in encrypted
        finally:
            stop(app)

        # Replace one credential and remove the other. The import must not
        # overwrite the first; only the explicitly enabled restore adds the second.
        for attrs, _ in [*originals, *ignored]:
            secret_tool("clear", attrs)
        secret_tool("clear", session)
        current = b"fixture only: existing in destination"
        secret_tool("store", smb, current, ("--label=Destination password",))
        settings = backup_profile(fresh, "[Network favorite 0]\nname=Existing\n"
                                         "root=smb://existing.invalid/share/\n")
        app = start(binary, fresh, left, right, chooser_cwd=True)
        try:
            before = settings.read_bytes()
            backup_import(path, passphrase="a wrong fixture passphrase")
            find(BACKUP_IMPORT, "Неверный пароль или копия повреждена.", Atspi.Role.LABEL)
            button(BACKUP_IMPORT, "Готово")
            assert settings.read_bytes() == before
            assert lookup(sftp) is None and lookup(smb) == current

            network, passwords = "Восстановить сетевые адреса", "Восстановить пароли (2)"
            backup_import(path, passphrase=BACKUP_PASSPHRASE)
            backup_option(BACKUP_IMPORT, network)
            backup_option(BACKUP_IMPORT, passwords, enabled=False)
            button(BACKUP_IMPORT, "Импортировать")
            find(BACKUP_IMPORT, "Настройки восстановлены", Atspi.Role.LABEL)
            button(BACKUP_IMPORT, "Готово")
            text = settings.read_text(encoding="utf-8")
            assert "existing.invalid" in text and hostname not in text
            assert lookup(sftp) is None and lookup(smb) == current

            backup_import(path, passphrase=BACKUP_PASSPHRASE)
            click(BACKUP_IMPORT, backup_option(BACKUP_IMPORT, network))
            click(BACKUP_IMPORT, backup_option(BACKUP_IMPORT, passwords))
            button(BACKUP_IMPORT, "Импортировать")
            find(BACKUP_IMPORT,
                 "Настройки уже применены. Перезапуск не нужен.\n"
                 "Паролей добавлено: 1. Уже было в хранилище: 1.", Atspi.Role.LABEL)
            button(BACKUP_IMPORT, "Готово")
            assert lookup(sftp) == originals[0][1]
            assert lookup(smb) == current
            assert all(lookup(attrs) is None for attrs, _ in ignored)
            assert lookup(session) is None
            text = settings.read_text(encoding="utf-8")
            assert hostname in text and share in text and "fixture only:" not in text
        finally:
            stop(app)
    finally:
        stop(daemon)


def run_settings_keyring_flow(binary, base):
    env = os.environ.copy()
    for name in ("GNOME_KEYRING_CONTROL", "GNOME_KEYRING_PID", "AT_SPI_BUS_ADDRESS"):
        env.pop(name, None)
    for name in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME",
                 "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
        folder = base / name.lower()
        folder.mkdir(mode=0o700)
        env[name] = str(folder)
    # AT-SPI can discover the parent accessibility bus through the X display.
    # Use a fresh display as well as a fresh session bus for the keyring test.
    sp.run(["xvfb-run", "-a", "-s", "-screen 0 1280x900x24 -noreset",
            "dbus-run-session", "--", sys.executable, str(Path(__file__).resolve()),
            binary, "--settings-keyring-child"], env=env, check=True, timeout=150)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--bench-large-panels", action="store_true")
    parser.add_argument("--bench-search", action="store_true")
    parser.add_argument("--repeats", type=int, default=7, help="timed trials per size (after warm-up)")
    parser.add_argument("--sync-only", action="store_true")
    parser.add_argument("--vault-only", action="store_true")
    parser.add_argument("--settings-only", action="store_true", help="only run settings backup checks")
    parser.add_argument("--search-templates-only", action="store_true", help="only run search template checks")
    parser.add_argument("--with-keyring", action="store_true", help="test password backup using a temporary keyring")
    parser.add_argument("--settings-keyring-child", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.repeats < 1:
        parser.error("--repeats must be positive")
    Atspi.set_timeout(1000, 1000)
    Atspi.init()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        send_keys = base / "send-keys"
        sp.run(["cc", Path(__file__).with_name("send-x11-keys.c"), "-lX11", "-ldl",
                "-o", send_keys], check=True, timeout=20)
        if args.bench_large_panels:
            benchmark_large_panels(binary, base, args.repeats)
            sys.exit(0)
        if args.bench_search:
            benchmark_search(binary, base, args.repeats)
            sys.exit(0)
        if args.settings_keyring_child:
            tests = (settings_keyring_flow,)
        elif args.sync_only:
            tests = (sync_flow,)
        elif args.vault_only:
            tests = (vault_flow,)
        elif args.settings_only:
            tests = (settings_backup_flow,)
        elif args.search_templates_only:
            tests = (search_templates_flow,)
        else:
            tests = (file_flows, search_templates_flow, search_results_flow, queue_flow,
                     queue_write_failure_flow, recovery_flow, queue_cancel_conflict_flow,
                     panel_flows, layout_navigation_flow, cross_volume_flow, preview_flow, html_preview_flow,
                     command_palette_flow,
                     command_palette_navigation_flow, workspace_flow, linked_panels_flow,
                     filter_panel_flow, refresh_address_flow, central_panel_flow, file_shelf_flow,
                     rename_undo_flow, settings_backup_flow, vault_flow, sync_flow)
        if args.with_keyring:
            tests = (*tests, run_settings_keyring_flow)
        for test in tests:
            fixture = base / test.__name__
            fixture.mkdir()
            test(binary, fixture)
            print(f"{test.__name__}: passed", flush=True)
