"""Exercise network actions against a mock on the isolated session bus."""

import os
import runpy
import subprocess as sp
import sys
import tempfile
from pathlib import Path

from gi.repository import Gio, GLib

ui = runpy.run_path(str(Path(__file__).with_name("verify-file-flows.py")))
Atspi, find, focus, nodes, wait_for = (
    ui[name] for name in ("Atspi", "find", "focus", "nodes", "wait_for")
)
Atspi.set_timeout(1000, 1000)
Atspi.init()

MAIN = "ar4yCommander"
POWER_MENU = "Питание и сеть"
TEMPORARY = "Отключить сеть на несколько секунд"

svc = "org.freedesktop.NetworkManager"
mgr = "/org/freedesktop/NetworkManager"
dev = mgr + "/Devices/1"
checkpoint = mgr + "/Checkpoint/1"
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
name_reply = bus.call_sync(
    "org.freedesktop.DBus",
    "/org/freedesktop/DBus",
    "org.freedesktop.DBus",
    "RequestName",
    GLib.Variant("(su)", (svc, 0)),
    None,
    Gio.DBusCallFlags.NONE,
    2000,
    None,
)
assert name_reply.unpack() == (1,), "Failed to acquire the mock NetworkManager name"
xml = f"""<node>
<interface name='{svc}'>
 <method name='GetDevices'><arg type='ao' direction='out'/></method>
 <method name='CheckpointCreate'><arg type='ao' direction='in'/><arg type='u' direction='in'/><arg type='u' direction='in'/><arg type='o' direction='out'/></method>
 <method name='CheckpointRollback'><arg type='o' direction='in'/><arg type='a{{su}}' direction='out'/></method>
</interface>
<interface name='{svc}.Device'>
 <property name='State' type='u' access='read'/><property name='Interface' type='s' access='read'/>
 <method name='Disconnect'/>
</interface></node>"""
manager_iface, device_iface = Gio.DBusNodeInfo.new_for_xml(xml).interfaces
mock_context = GLib.MainContext.new()
events = []
timer = None
fail = [True]


def fire(*_):
    events.append("auto-rollback")
    return False


def method(conn, sender, path, iface, name, args, inv):
    global timer
    values = args.unpack()
    if name == "GetDevices":
        inv.return_value(GLib.Variant("(ao)", ([dev],)))
    elif name == "CheckpointCreate":
        assert values[0] == [dev] and values[2] == 0, values
        if fail[0]:
            events.append("checkpoint-refused")
            inv.return_dbus_error(svc + ".PermissionDenied", "Test checkpoint refused")
        else:
            events.append(("checkpoint", values[1]))
            timer = GLib.timeout_source_new(values[1] * 1000)
            timer.set_callback(fire)
            timer.attach(mock_context)
            inv.return_value(GLib.Variant("(o)", (checkpoint,)))
    elif name == "Disconnect":
        events.append("disconnect")
        inv.return_value(GLib.Variant("()", ()))
    elif name == "CheckpointRollback":
        assert values == (checkpoint,), values
        timer.destroy()
        events.append("manual-rollback")
        inv.return_value(GLib.Variant("(a{su})", ({dev: 0},)))


def prop(conn, sender, path, iface, name):
    return {"State": GLib.Variant("u", 100), "Interface": GLib.Variant("s", "eth0")}[
        name
    ]


# Dispatch mock requests while waiting for network events, without running a
# GLib loop in a second thread alongside the accessibility client.
mock_context.push_thread_default()
try:
    bus.register_object(mgr, manager_iface, method, None, None)
    bus.register_object(dev, device_iface, method, prop, None)
finally:
    mock_context.pop_thread_default()


def activate(node):
    action = node.get_action_iface()
    assert action is not None and action.do_action(0), node.get_name()


def wait_event(event, *, count=1):
    def received():
        while mock_context.pending():
            mock_context.iteration(False)
        return events.count(event) >= count

    wait_for(received, f"network event {event!r} (count={count})", timeout=5)


def menu_item(menu, label, *, size, index):
    def match():
        items = [node for node in nodes(menu) if node.get_role() == Atspi.Role.MENU_ITEM]
        names = [item.get_name() for item in items]
        if label in names:
            return items[names.index(label)]
        # GTK 4.14 can expose the submenu items without accessible names.
        # Only use the known order on the expected menu page.
        if len(items) == size and not any(names):
            return items[index]
        return None

    return wait_for(match, label)


def select_network(label, index):
    activate(find(MAIN, POWER_MENU, Atspi.Role.TOGGLE_BUTTON, ready=True))
    menu = find(MAIN, POWER_MENU, Atspi.Role.MENU)
    activate(menu_item(menu, "Сеть", size=9, index=8))
    activate(menu_item(menu, label, size=6, index=index))


def temporary(seconds):
    select_network(TEMPORARY + "…", 2)
    spin = find(TEMPORARY, role=Atspi.Role.SPIN_BUTTON, ready=True)
    assert spin.get_value_iface().set_current_value(seconds)
    activate(find(TEMPORARY, "Подтвердить", Atspi.Role.PUSH_BUTTON, ready=True))


def dismiss_refusal():
    title = "Временное отключение сети"
    label = wait_for(
        lambda: next((node for node in nodes(Atspi.get_desktop(0))
                      if node.get_role() == Atspi.Role.LABEL and node.get_name() == title), None),
        title,
    )
    dialog = label.get_parent()
    while dialog is not None and dialog.get_role() not in (Atspi.Role.DIALOG, Atspi.Role.ALERT):
        dialog = dialog.get_parent()
    assert dialog is not None, title
    (close,) = [node for node in nodes(dialog) if node.get_role() == Atspi.Role.PUSH_BUTTON]
    activate(close)


with tempfile.TemporaryDirectory() as test:
    env = dict(
        os.environ,
        DBUS_SYSTEM_BUS_ADDRESS=os.environ["DBUS_SESSION_BUS_ADDRESS"],
        GTK_A11Y="atspi",
        GDK_BACKEND="x11",
        GSK_RENDERER="cairo",
        GTK_THEME="Adwaita:dark",
        XDG_CONFIG_HOME=test,
    )
    app = sp.Popen([Path(sys.argv[1]).resolve(strict=True)], cwd=test, env=env)
    try:
        focus(MAIN)
        temporary(5)
        wait_event("checkpoint-refused")
        assert "disconnect" not in events, events
        dismiss_refusal()
        focus(MAIN)
        fail[0] = False
        temporary(5)
        wait_event("disconnect")
        find(MAIN, "NetworkManager восстановит подключение по таймеру (5 с).", Atspi.Role.LABEL)
        select_network("Завершить отключение досрочно", 5)
        wait_event("manual-rollback")
        find(MAIN, "Подключения восстановлены.", Atspi.Role.LABEL)
        temporary(2)
        wait_event(("checkpoint", 2))
        wait_event("disconnect", count=2)
        app.terminate()
        app.wait(timeout=5)
        wait_event("auto-rollback")
        assert events == [
            "checkpoint-refused", ("checkpoint", 5), "disconnect", "manual-rollback",
            ("checkpoint", 2), "disconnect", "auto-rollback",
        ], events
        print(events, flush=True)
    finally:
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=5)
