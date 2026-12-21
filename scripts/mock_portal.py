#!/usr/bin/env python3
"""A minimal fake xdg-desktop-portal for PixPilot's Wayland CI test.

Serves org.freedesktop.portal.Desktop on the session bus with the
RemoteDesktop, ScreenCast, Screenshot and GlobalShortcuts interfaces,
answers every request at once (as if the user clicked "Allow"), and
appends one JSON line per call to $MOCK_LOG. A second name,
org.pixpilot.MockControl, lets the test fire the user-side events:
closing the remote session from the desktop indicator and pressing the
emergency shortcut.

    dbus-run-session -- python3 scripts/mock_portal.py

Needs python3-dbus and python3-gi. Test-only: never install it.
"""

import json
import os
import struct
import sys
import tempfile
import zlib

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

BUS = "org.freedesktop.portal.Desktop"
PATH = "/org/freedesktop/portal/desktop"
RD = "org.freedesktop.portal.RemoteDesktop"
SC = "org.freedesktop.portal.ScreenCast"
SS = "org.freedesktop.portal.Screenshot"
GS = "org.freedesktop.portal.GlobalShortcuts"
PROPS = "org.freedesktop.DBus.Properties"
REQ = "org.freedesktop.portal.Request"
SESSION = "org.freedesktop.portal.Session"

LOG = os.environ.get("MOCK_LOG", "/tmp/mock_portal.log")
# Logical layout of the fake monitor, and the HiDPI factor of screenshots.
MON_W, MON_H = int(os.environ.get("MOCK_W", "1280")), int(os.environ.get("MOCK_H", "800"))
SCALE = int(os.environ.get("MOCK_SCALE", "2"))
NODE = 42


def log(method, **kw):
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(json.dumps({"method": method, **kw}) + "\n")


def plain(v):
    """dbus-python values to JSON-friendly ones."""
    if isinstance(v, dict):
        return {str(k): plain(x) for k, x in v.items()}
    if isinstance(v, (list, tuple)):
        return [plain(x) for x in v]
    if isinstance(v, dbus.Boolean):
        return bool(v)
    if isinstance(v, (int, dbus.Byte)):
        return int(v)
    if isinstance(v, float):
        return float(v)
    return str(v)


def member(name):
    """Expose a method under another D-Bus member name (dbus-python keys
    methods by Python name, and two interfaces both have CreateSession)."""

    def deco(func):
        func.__name__ = name
        return func

    return deco


def sender_id(sender):
    return sender.lstrip(":").replace(".", "_")


def write_png(path, w, h):
    """Solid colour RGB PNG of w x h (fast: identical rows)."""
    row = b"\x00" + bytes([30, 160, 220]) * w
    raw = zlib.compress(row * h, 6)

    def chunk(kind, data):
        c = struct.pack(">I", len(data)) + kind + data
        return c + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n")
        f.write(chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)))
        f.write(chunk(b"IDAT", raw))
        f.write(chunk(b"IEND", b""))


class Request(dbus.service.Object):
    def __init__(self, bus, path):
        super().__init__(bus, path)

    @dbus.service.signal(REQ, signature="ua{sv}")
    def Response(self, code, results):
        pass

    @dbus.service.method(REQ)
    def Close(self):
        pass


class SessionObj(dbus.service.Object):
    def __init__(self, bus, path, kind):
        super().__init__(bus, path)
        self.path = path
        self.kind = kind

    @dbus.service.method(SESSION)
    def Close(self):
        log("Session.Close", kind=self.kind)
        GLib.idle_add(self._drop)

    def _drop(self):
        try:
            self.remove_from_connection()
        except Exception:  # noqa: BLE001 - already gone
            pass
        return False

    @dbus.service.signal(SESSION, signature="a{sv}")
    def Closed(self, details):
        pass


class Portal(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(bus, PATH)
        self.bus = bus
        self.sessions = {}
        self.tokens = 0
        self.remote = None
        self.shortcut_session = None

    # ---- plumbing ---------------------------------------------------------

    def respond(self, sender, options, results):
        token = str(options.get("handle_token", "t"))
        path = f"{PATH}/request/{sender_id(sender)}/{token}"
        req = Request(self.bus, path)

        def fire():
            req.Response(dbus.UInt32(0), dbus.Dictionary(results, signature="sv"))
            GLib.timeout_add(2000, lambda: req.remove_from_connection() or False)
            return False

        GLib.timeout_add(30, fire)
        return dbus.ObjectPath(path)

    def new_session(self, sender, options, kind):
        token = str(options.get("session_handle_token", "s"))
        path = f"{PATH}/session/{sender_id(sender)}/{token}"
        self.sessions[path] = SessionObj(self.bus, path, kind)
        return path

    # ---- properties -------------------------------------------------------

    VERSIONS = {RD: 2, SC: 5, SS: 2, GS: 1}

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, iface, prop):
        return self.GetAll(iface)[prop]

    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, iface):
        props = {"version": dbus.UInt32(self.VERSIONS.get(str(iface), 1))}
        if iface == RD:
            props["AvailableDeviceTypes"] = dbus.UInt32(7)
        if iface == SC:
            props["AvailableSourceTypes"] = dbus.UInt32(3)
            props["AvailableCursorModes"] = dbus.UInt32(7)
        return dbus.Dictionary(props, signature="sv")

    # ---- RemoteDesktop ----------------------------------------------------

    @dbus.service.method(RD, in_signature="a{sv}", out_signature="o", sender_keyword="sender")
    def CreateSession(self, options, sender=None):
        path = self.new_session(sender, options, "remote")
        self.remote = path
        log("RemoteDesktop.CreateSession")
        return self.respond(sender, options, {"session_handle": path})

    @dbus.service.method(RD, in_signature="oa{sv}", out_signature="o", sender_keyword="sender")
    def SelectDevices(self, session, options, sender=None):
        log("RemoteDesktop.SelectDevices", options=plain(options))
        return self.respond(sender, options, {})

    @dbus.service.method(RD, in_signature="osa{sv}", out_signature="o", sender_keyword="sender")
    def Start(self, session, parent, options, sender=None):
        self.tokens += 1
        log("RemoteDesktop.Start")
        stream = dbus.Struct(
            (
                dbus.UInt32(NODE),
                dbus.Dictionary(
                    {
                        "position": dbus.Struct((dbus.Int32(0), dbus.Int32(0)), signature="ii"),
                        "size": dbus.Struct((dbus.Int32(MON_W), dbus.Int32(MON_H)), signature="ii"),
                        "source_type": dbus.UInt32(1),
                    },
                    signature="sv",
                ),
            ),
            signature="ua{sv}",
        )
        return self.respond(
            sender,
            options,
            {
                "devices": dbus.UInt32(3),
                "streams": dbus.Array([stream], signature="(ua{sv})"),
                "restore_token": f"mock-token-{self.tokens}",
            },
        )

    @dbus.service.method(RD, in_signature="oa{sv}dd")
    def NotifyPointerMotion(self, session, options, dx, dy):
        log("NotifyPointerMotion", dx=float(dx), dy=float(dy))

    @dbus.service.method(RD, in_signature="oa{sv}udd")
    def NotifyPointerMotionAbsolute(self, session, options, stream, x, y):
        log("NotifyPointerMotionAbsolute", stream=int(stream), x=float(x), y=float(y))

    @dbus.service.method(RD, in_signature="oa{sv}iu")
    def NotifyPointerButton(self, session, options, button, state):
        log("NotifyPointerButton", button=int(button), state=int(state))

    @dbus.service.method(RD, in_signature="oa{sv}ui")
    def NotifyPointerAxisDiscrete(self, session, options, axis, steps):
        log("NotifyPointerAxisDiscrete", axis=int(axis), steps=int(steps))

    @dbus.service.method(RD, in_signature="oa{sv}iu")
    def NotifyKeyboardKeysym(self, session, options, keysym, state):
        log("NotifyKeyboardKeysym", keysym=int(keysym), state=int(state))

    @dbus.service.method(RD, in_signature="oa{sv}iu")
    def NotifyKeyboardKeycode(self, session, options, keycode, state):
        log("NotifyKeyboardKeycode", keycode=int(keycode), state=int(state))

    # ---- ScreenCast -------------------------------------------------------

    @dbus.service.method(SC, in_signature="oa{sv}", out_signature="o", sender_keyword="sender")
    def SelectSources(self, session, options, sender=None):
        log("ScreenCast.SelectSources", options=plain(options))
        return self.respond(sender, options, {})

    # ---- Screenshot -------------------------------------------------------

    @dbus.service.method(SS, in_signature="sa{sv}", out_signature="o", sender_keyword="sender")
    def Screenshot(self, parent, options, sender=None):
        log("Screenshot.Screenshot", options=plain(options))
        fd, path = tempfile.mkstemp(prefix="Screenshot from mock ", suffix=".png")
        os.close(fd)
        write_png(path, MON_W * SCALE, MON_H * SCALE)
        uri = "file://" + path.replace(" ", "%20")
        return self.respond(sender, options, {"uri": uri})

    # ---- GlobalShortcuts --------------------------------------------------

    @dbus.service.method(GS, in_signature="a{sv}", out_signature="o", sender_keyword="sender")
    @member("CreateSession")
    def gs_create_session(self, options, sender=None):
        path = self.new_session(sender, options, "shortcuts")
        self.shortcut_session = path
        log("GlobalShortcuts.CreateSession")
        return self.respond(sender, options, {"session_handle": path})

    @dbus.service.method(GS, in_signature="oa(sa{sv})sa{sv}", out_signature="o", sender_keyword="sender")
    def BindShortcuts(self, session, shortcuts, parent, options, sender=None):
        log("GlobalShortcuts.BindShortcuts", shortcuts=plain(shortcuts))
        bound = dbus.Array(
            [
                dbus.Struct(
                    (
                        sid,
                        dbus.Dictionary(
                            {"description": info.get("description", ""), "trigger_description": "Ctrl+Alt+F10"},
                            signature="sv",
                        ),
                    ),
                    signature="sa{sv}",
                )
                for sid, info in shortcuts
            ],
            signature="(sa{sv})",
        )
        return self.respond(sender, options, {"shortcuts": bound})

    @dbus.service.signal(GS, signature="osta{sv}")
    def Activated(self, session, shortcut_id, timestamp, options):
        pass


class Control(dbus.service.Object):
    """Test hooks: what the user would do on a real desktop."""

    def __init__(self, bus, portal):
        super().__init__(bus, "/control")
        self.portal = portal

    @dbus.service.method("org.pixpilot.MockControl")
    def CloseRemote(self):
        path = self.portal.remote
        log("control.CloseRemote", session=str(path))
        if path in self.portal.sessions:
            self.portal.sessions[path].Closed(dbus.Dictionary({}, signature="sv"))

    @dbus.service.method("org.pixpilot.MockControl")
    def FireShortcut(self):
        log("control.FireShortcut")
        self.portal.Activated(
            dbus.ObjectPath(self.portal.shortcut_session or "/"),
            "emergency-stop",
            dbus.UInt64(0),
            dbus.Dictionary({}, signature="sv"),
        )


def main():
    DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    portal = Portal(bus)
    control = Control(bus, portal)
    names = [dbus.service.BusName(BUS, bus), dbus.service.BusName("org.pixpilot.MockControl", bus)]
    print("mock portal ready", file=sys.stderr, flush=True)
    _keep = (portal, control, names)
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()
