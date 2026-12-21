#!/usr/bin/env python3
"""PixPilot desktop end-to-end test, for a disposable CI desktop.

Linux: runs against the real X server named by $DISPLAY (CI starts Xvfb
and a window manager). macOS: runs on the runner's logged-in desktop,
whose terminal is allowed Accessibility and Screen Recording.

Starts a Tk window the test owns, launches
`PixPilot mcp`, arms consent with `PixPilot arm`, then drives MCP over
stdio: status, windows, screenshot, click into the entry, type_text,
press_key enter, clipboard round trip, stop. The Tk app writes what it
received to a file; the test compares it with what was typed.

It refuses to run outside CI (`GITHUB_ACTIONS=true` and
`PIXPILOT_TEST_DISPOSABLE=1`): it sends real input to the display.

    python3 scripts/desktop_e2e.py target/debug/PixPilot

Exit code 0 = pass, 1 = fail.
"""

import base64
import json
import os
import subprocess
import sys
import tempfile
import time

MAC = sys.platform == "darwin"
TYPED = "Hello from PixPilot, %s! 42 \u00e9t\u00e9" % ("macOS" if MAC else "X11")


def fail(msg):
    print(f"FAIL: {msg}", file=sys.stderr)
    sys.exit(1)


TK_APP = r"""
import sys, tkinter as tk
out = sys.argv[1]
root = tk.Tk()
root.title("PixPilot e2e target")
root.geometry("420x120+200+150")
entry = tk.Entry(root, font=("Helvetica", 14))
entry.pack(fill="x", padx=20, pady=40)
entry.focus_set()
def done(_event=None):
    with open(out, "w", encoding="utf-8") as f:
        f.write(entry.get())
    root.after(200, root.destroy)
entry.bind("<Return>", done)
root.lift()
root.attributes("-topmost", True)
root.after(60000, root.destroy)
root.mainloop()
"""


class Mcp:
    def __init__(self, exe, env):
        self.proc = subprocess.Popen(
            [exe, "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=sys.stderr,
            env=env,
            text=True,
            encoding="utf-8",
        )
        self.next_id = 1

    def send(self, msg):
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()

    def request(self, method, params=None):
        rid = self.next_id
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params or {}})
        deadline = time.time() + 30
        while time.time() < deadline:
            line = self.proc.stdout.readline()
            if not line:
                fail(f"MCP server closed stdout during {method}")
            msg = json.loads(line)
            if msg.get("id") == rid:
                if "error" in msg:
                    fail(f"{method}: {msg['error']}")
                return msg["result"]
        fail(f"timeout waiting for {method}")
        return None

    def call(self, name, args=None, ok=True):
        res = self.request("tools/call", {"name": name, "arguments": args or {}})
        if ok and res.get("isError"):
            fail(f"{name} failed: {res.get('content')}")
        return res

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(10)
        except Exception:  # noqa: BLE001 - best-effort cleanup
            self.proc.kill()


def text_of(res):
    return "".join(c.get("text", "") for c in res.get("content", []) if c.get("type") == "text")


def main():
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("PIXPILOT_TEST_DISPOSABLE") != "1":
        fail("refusing to send real input outside the disposable CI display")
    if len(sys.argv) != 2:
        fail("usage: desktop_e2e.py <PixPilot binary>")
    exe = os.path.abspath(sys.argv[1])
    state = tempfile.mkdtemp(prefix="pixpilot-e2e-")
    # Isolated consent state: `~/Library/Application Support` on macOS,
    # `$XDG_STATE_HOME` on Linux.
    env = dict(os.environ, HOME=state) if MAC else dict(os.environ, XDG_STATE_HOME=state)
    out_file = os.path.join(state, "typed.txt")

    app = subprocess.Popen([sys.executable, "-c", TK_APP, out_file])
    mcp = Mcp(exe, env)
    try:
        time.sleep(2.0)
        init = mcp.request(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "pixpilot-e2e", "version": "1"},
            },
        )
        print("server:", init.get("serverInfo"))
        mcp.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

        # Not armed yet: input must be refused.
        denied = mcp.call("click", {"x": 10, "y": 10}, ok=False)
        if not denied.get("isError"):
            fail("click was accepted before consent")

        # The mcp child holds the emergency stop; arm through the CLI.
        for _ in range(50):
            st = json.loads(subprocess.check_output([exe, "state"], env=env, text=True))
            if st["hotkey"]:
                break
            time.sleep(0.2)
        else:
            fail(f"the emergency stop was never registered: {st}")
        subprocess.check_call([exe, "arm"], env=env)

        status = json.loads(text_of(mcp.call("status")))
        print("status:", status)
        if status.get("state") != "active":
            fail(f"not active after arm: {status}")

        mcp.call("set_cursor", {"name": "E2E", "color": "teal"})

        def find_target(wins):
            # macOS hides window titles without Screen Recording; the id
            # carries the owner pid either way (`mac:<number>:<pid>`).
            return next(
                (
                    w
                    for w in wins
                    if w["title"] == "PixPilot e2e target"
                    or (MAC and w["id"].endswith(":%d" % app.pid) and w["width"] > 100)
                ),
                None,
            )

        deadline = time.time() + 20
        while True:
            wins = json.loads(text_of(mcp.call("windows")))["windows"]
            target = find_target(wins)
            if target is not None or time.time() > deadline:
                break
            time.sleep(0.5)
        print("windows:", [(w["id"], w["title"], w["x"], w["y"], w["width"], w["height"]) for w in wins])
        if target is None:
            fail("the Tk window is missing from `windows`")

        shot = mcp.call("screenshot")
        images = [c for c in shot["content"] if c.get("type") == "image"]
        if not images or not base64.b64decode(images[0]["data"]).startswith(b"\x89PNG"):
            fail("screenshot returned no PNG")

        cx = target["x"] + target["width"] // 2
        cy = target["y"] + target["height"] // 2
        mcp.call("click", {"x": cx, "y": cy})
        time.sleep(0.8 if MAC else 0.3)
        if MAC:
            # The first click on a background app only brings it to the
            # front; the second one lands in the entry.
            mcp.call("click", {"x": cx, "y": cy})
            time.sleep(0.5)
        mcp.call("type_text", {"text": TYPED})
        time.sleep(0.3)
        mcp.call("press_key", {"key": "enter"})

        deadline = time.time() + 10
        while time.time() < deadline and not os.path.exists(out_file):
            time.sleep(0.1)
        if not os.path.exists(out_file):
            fail("the Tk app never received Enter")
        got = open(out_file, encoding="utf-8").read()
        if got != TYPED:
            fail(f"typed text mismatch: {got!r} != {TYPED!r}")
        print("typed text OK:", got)

        mcp.call("clipboard_write", {"text": "pixpilot clipboard marker"})
        clip = json.loads(text_of(mcp.call("clipboard_read")))
        if clip.get("text") != "pixpilot clipboard marker":
            fail(f"clipboard round trip: {clip}")
        print("clipboard OK")

        reserved = mcp.call("press_key", {"key": "ctrl+alt+f10"}, ok=False)
        if not reserved.get("isError"):
            fail("the emergency-stop chord was accepted")

        mcp.call("stop")
        after = mcp.call("click", {"x": cx, "y": cy}, ok=False)
        if not after.get("isError"):
            fail("click accepted after stop")
        print("PASS")
    finally:
        mcp.close()
        app.kill()


if __name__ == "__main__":
    main()
