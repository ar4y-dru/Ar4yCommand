"""Exercise network actions against a mock on the isolated session bus."""

import os
import subprocess as sp
import sys
import tempfile
import threading
import time

from gi.repository import Gio, GLib

svc = "org.freedesktop.NetworkManager"
mgr = "/org/freedesktop/NetworkManager"
dev = mgr + "/Devices/1"
checkpoint = mgr + "/Checkpoint/1"
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
bus.call_sync(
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
events = []
timer = None
fail = [True]


def fire():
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
            timer = GLib.timeout_add(values[1] * 1000, fire)
            inv.return_value(GLib.Variant("(o)", (checkpoint,)))
    elif name == "Disconnect":
        events.append("disconnect")
        inv.return_value(GLib.Variant("()", ()))
    elif name == "CheckpointRollback":
        assert values == (checkpoint,), values
        GLib.source_remove(timer)
        events.append("manual-rollback")
        inv.return_value(GLib.Variant("(a{su})", ({dev: 0},)))


def prop(conn, sender, path, iface, name):
    return {"State": GLib.Variant("u", 100), "Interface": GLib.Variant("s", "eth0")}[
        name
    ]


bus.register_object(mgr, manager_iface, method, None, None)
bus.register_object(dev, device_iface, method, prop, None)
loop = GLib.MainLoop()
threading.Thread(target=loop.run, daemon=True).start()


def x(*a):
    return sp.check_output(("xdotool", *a), text=True).strip()


def click(a, b):
    x("mousemove", str(a), str(b), "click", "1")
    time.sleep(0.2)


def wait_event(event):
    for _ in range(50):
        if event in events:
            return
        time.sleep(0.1)
    raise AssertionError((event, events))


with tempfile.TemporaryDirectory() as test:
    env = dict(
        os.environ,
        DBUS_SYSTEM_BUS_ADDRESS=os.environ["DBUS_SESSION_BUS_ADDRESS"],
        GTK_A11Y="none",
        GDK_BACKEND="x11",
        GSK_RENDERER="cairo",
        GTK_THEME="Adwaita:dark",
        XDG_CONFIG_HOME=test,
    )
    app = sp.Popen([sys.argv[1]], cwd=test, env=env)
    try:
        w = sp.check_output(
            (
                "timeout",
                "8",
                "xdotool",
                "search",
                "--sync",
                "--onlyvisible",
                "--name",
                "^ar4yCommander$",
            ),
            text=True,
        ).splitlines()[0]
        x("windowfocus", "--sync", w)
        time.sleep(0.5)

        def select(y):
            click(1090, 70)
            click(1020, 345)
            click(1020, y)

        def temporary(seconds):
            select(164)
            d = x(
                "search",
                "--onlyvisible",
                "--name",
                "^Отключить сеть на несколько секунд$",
            ).splitlines()[0]
            x("windowfocus", "--sync", d)
            r = {
                k: int(v)
                for k, v in (
                    line.split("=")
                    for line in x("getwindowgeometry", "--shell", d).splitlines()
                )
                if k != "WINDOW"
            }
            click(r["X"] + 70, r["Y"] + 53)
            x("key", "ctrl+a")
            x("type", str(seconds))
            click(r["X"] + r["WIDTH"] - 62, r["Y"] + r["HEIGHT"] - 24)

        temporary(5)
        wait_event("checkpoint-refused")
        assert "disconnect" not in events, events
        time.sleep(0.2)
        x("key", "Escape")
        x("windowfocus", "--sync", w)
        fail[0] = False
        temporary(5)
        wait_event("disconnect")
        select(254)
        wait_event("manual-rollback")
        temporary(2)
        wait_event(("checkpoint", 2))
        for _ in range(20):
            if events.count("disconnect") == 2:
                break
            time.sleep(0.05)
        assert events.count("disconnect") == 2, events
        app.terminate()
        app.wait(timeout=5)
        wait_event("auto-rollback")
        print(events, flush=True)
    finally:
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=5)
