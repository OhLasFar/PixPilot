#!/usr/bin/env python3
"""PixPilot Wayland (portal) end-to-end test against scripts/mock_portal.py.

Runs `PixPilot mcp` with PIXPILOT_BACKEND=portal on a private session bus
where the mock portal answers like a desktop whose user clicks "Allow",
and checks the exact D-Bus traffic: session setup with a persistent
restore token, absolute pointer motion on the monitor stream, buttons,
keysyms, wheel, the HiDPI screenshot scaled back to logical pixels, and
every way consent ends (desktop indicator, emergency shortcut, stop
tool) closing the remote session.

    dbus-run-session -- sh -c 'python3 scripts/mock_portal.py & sleep 1;
        python3 scripts/wayland_e2e.py target/debug/PixPilot'

$DISPLAY must point at a disposable X server (banner and cursor still
use XWayland). CI only: refuses to run outside the disposable runner.
"""

import base64
import glob
import json
import os
import struct
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from linux_e2e import Mcp, fail, text_of  # noqa: E402

LOG = os.environ.get("MOCK_LOG", "/tmp/mock_portal.log")


def calls(method=None):
    if not os.path.exists(LOG):
        return []
    with open(LOG, encoding="utf-8") as f:
        rows = [json.loads(line) for line in f if line.strip()]
    return [r for r in rows if method is None or r["method"] == method]


def wait_for(pred, what, timeout=10):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if pred():
            return
        time.sleep(0.1)
    fail(f"timed out waiting for {what}; log: {calls()}")


def control(member):
    subprocess.check_call(
        [
            "dbus-send",
            "--session",
            "--print-reply",
            "--dest=org.pixpilot.MockControl",
            "/control",
            f"org.pixpilot.MockControl.{member}",
        ],
        stdout=subprocess.DEVNULL,
    )


def main():
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("PIXPILOT_TEST_DISPOSABLE") != "1":
        fail("refusing to run outside the disposable CI runner")
    if len(sys.argv) != 2:
        fail("usage: wayland_e2e.py <PixPilot binary>")
    exe = os.path.abspath(sys.argv[1])
    state = tempfile.mkdtemp(prefix="pixpilot-wl-")
    env = dict(os.environ, XDG_STATE_HOME=state, PIXPILOT_BACKEND="portal", MOCK_LOG=LOG)

    def armed():
        return json.loads(subprocess.check_output([exe, "state"], env=env, text=True))["armed"]

    mcp = Mcp(exe, env)
    try:
        mcp.request(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "pixpilot-wayland-e2e", "version": "1"},
            },
        )
        mcp.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

        # The emergency stop is bound through GlobalShortcuts at startup.
        wait_for(lambda: calls("GlobalShortcuts.BindShortcuts"), "the emergency shortcut binding")
        bound = calls("GlobalShortcuts.BindShortcuts")[0]["shortcuts"]
        if bound[0][0] != "emergency-stop" or bound[0][1].get("preferred_trigger") != "CTRL+ALT+F10":
            fail(f"unexpected shortcut binding: {bound}")
        print("shortcut bound:", bound)

        if not mcp.call("click", {"x": 10, "y": 10}, ok=False).get("isError"):
            fail("click accepted before consent")
        if calls("RemoteDesktop.Start"):
            fail("a remote session started before consent")

        wait_for(lambda: json.loads(subprocess.check_output([exe, "state"], env=env, text=True))["hotkey"], "hotkey role")
        subprocess.check_call([exe, "arm"], env=env)

        # First action: the remote session starts (persistent, monitors).
        mcp.call("click", {"x": 100, "y": 200})
        sel = calls("RemoteDesktop.SelectDevices")[-1]["options"]
        if sel.get("types") != 3 or sel.get("persist_mode") != 2 or "restore_token" in sel:
            fail(f"SelectDevices options: {sel}")
        src = calls("ScreenCast.SelectSources")[-1]["options"]
        if src.get("types") != 1 or src.get("multiple") is not True:
            fail(f"SelectSources options: {src}")
        motion = calls("NotifyPointerMotionAbsolute")
        if motion[-1] != {"method": "NotifyPointerMotionAbsolute", "stream": 42, "x": 100.0, "y": 200.0}:
            fail(f"pointer motion: {motion}")
        buttons = [(c["button"], c["state"]) for c in calls("NotifyPointerButton")]
        if buttons != [(0x110, 1), (0x110, 0)]:
            fail(f"buttons: {buttons}")
        token_file = os.path.join(state, "PixPilot", "portal.token")
        if open(token_file, encoding="utf-8").read() != "mock-token-1":
            fail("restore token not saved")
        if oct(os.stat(token_file).st_mode & 0o777) != "0o600":
            fail("restore token file is not private")
        print("click OK")

        mcp.call("type_text", {"text": "Hi!\n"})
        keys = [(c["keysym"], c["state"]) for c in calls("NotifyKeyboardKeysym")]
        want = [(0x48, 1), (0x48, 0), (0x69, 1), (0x69, 0), (0x21, 1), (0x21, 0), (0xFF0D, 1), (0xFF0D, 0)]
        if keys != want:
            fail(f"typed keysyms: {keys}")
        mcp.call("press_key", {"key": "ctrl+shift+t"})
        keys = [(c["keysym"], c["state"]) for c in calls("NotifyKeyboardKeysym")][len(want):]
        if keys != [(0xFFE3, 1), (0xFFE1, 1), (0x74, 1), (0x74, 0), (0xFFE1, 0), (0xFFE3, 0)]:
            fail(f"chord keysyms: {keys}")
        print("keyboard OK")

        # Two steps up: the portal counts positive steps downwards.
        mcp.call("scroll", {"x": 300, "y": 300, "steps": 2})
        axis = [(c["axis"], c["steps"]) for c in calls("NotifyPointerAxisDiscrete")]
        if axis != [(0, -1), (0, -1)]:
            fail(f"wheel: {axis}")
        print("scroll OK:", axis)

        mcp.call("drag", {"x1": 10, "y1": 10, "x2": 200, "y2": 120})
        buttons = [(c["button"], c["state"]) for c in calls("NotifyPointerButton")]
        if buttons[-2:] != [(0x110, 1), (0x110, 0)]:
            fail(f"drag buttons: {buttons}")
        if calls("NotifyPointerMotionAbsolute")[-1]["x"] != 200.0:
            fail("drag did not end on its target")
        print("drag OK")

        if not mcp.call("click", {"x": 5000, "y": 10}, ok=False).get("isError"):
            fail("a click off every monitor was accepted")

        shot = mcp.call("screenshot")
        data = base64.b64decode(next(c for c in shot["content"] if c.get("type") == "image")["data"])
        width, height = struct.unpack(">II", data[16:24])
        if (width, height) != (1280, 800):
            fail(f"screenshot not scaled to logical pixels: {width}x{height}")
        if glob.glob(os.path.join(tempfile.gettempdir(), "Screenshot from mock *.png")):
            fail("the portal's screenshot file was left behind")
        print("screenshot OK:", width, height)

        # The desktop's remote-control indicator ends consent.
        control("CloseRemote")
        wait_for(lambda: not armed(), "consent revoked by the desktop indicator", 5)
        print("desktop indicator stop OK")

        # Re-arm: the saved token skips the dialog.
        subprocess.check_call([exe, "arm"], env=env)
        mcp.call("move_mouse", {"x": 50, "y": 60})
        sel = calls("RemoteDesktop.SelectDevices")[-1]["options"]
        if sel.get("restore_token") != "mock-token-1":
            fail(f"restore token not reused: {sel}")
        print("restore token reused")

        # The emergency shortcut ends consent and closes the session.
        control("FireShortcut")
        wait_for(lambda: not armed(), "consent revoked by the shortcut", 5)
        wait_for(lambda: any(c.get("kind") == "remote" for c in calls("Session.Close")), "session close")
        print("emergency shortcut OK")

        # The stop tool closes the session too.
        closes = len(calls("Session.Close"))
        subprocess.check_call([exe, "arm"], env=env)
        mcp.call("move_mouse", {"x": 70, "y": 80})
        mcp.call("stop")
        wait_for(lambda: len(calls("Session.Close")) > closes, "session close after stop")
        if not mcp.call("click", {"x": 10, "y": 10}, ok=False).get("isError"):
            fail("click accepted after stop")
        print("stop OK")

        status = json.loads(text_of(mcp.call("status")))
        if status["workspace"]["available"] != ["user"]:
            fail(f"workspace: {status['workspace']}")
        print("PASS")
    finally:
        mcp.close()


if __name__ == "__main__":
    main()
