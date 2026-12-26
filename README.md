# PixPilot

An optional, standalone companion to [PixTray](https://github.com/OhLasFar/pixtray)
for explicitly user-authorized agent mouse and keyboard control on Windows,
Linux (X11 and Wayland) and macOS.
PixTray gives agents eyes only: it never clicks and never types. PixPilot is
the separate, opt-in project that adds hands, strictly behind a single local
toggle covering the whole desktop, always until the user stops it.

Windows x64 with the Microsoft Edge WebView2 Runtime. Interface in English
and French. Linux x64 on X11 or Wayland (see [Linux](#linux-x11-and-wayland)).
macOS 11 or later, Apple silicon and Intel (see [macOS](#macos)).
[Download the latest release](https://github.com/OhLasFar/PixPilot/releases/latest).

## Consent model

By default PixPilot never grants control on its own (see
[`bypass_all`](#skipping-the-manual-arm-bypass_all) for the opt-out).
Agent control exists only when both of these hold at once:

- the local user armed **Agent control** (the tray toggle or the control
  window switch). Consent is always the whole desktop on every monitor,
  **until stopped**: there is no timer and no per-window scope,
- the emergency stop hotkey **Ctrl+Alt+F10** is held by some PixPilot
  process (the switch stays locked without it).

The armed state lives in `%LOCALAPPDATA%\PixPilot\session.json` so the
resident tray instance and every `PixPilot.exe mcp` child see the same
truth. A client disconnect never revokes it; **Stop** (tray, control
window, the pink banner, the `stop` tool), **Ctrl+Alt+F10**, or quitting
PixPilot ends it.

While armed, the pink top banner (click = stop, right-click = move to
the other corner) and the tray icon in its hot state are always on
screen.

### Skipping the manual arm (`bypass_all`)

Set `bypass_all` in `%LOCALAPPDATA%\PixPilot\config.json` to make every
PixPilot process arm consent itself at start - the agent acts with no
**Agent control** step at all:

```json
{
  "bypass_all": true
}
```

`config.json` sits next to `session.json` (`$XDG_STATE_HOME/PixPilot`,
default `~/.local/state/PixPilot`, on Linux; `~/Library/Application
Support/PixPilot` on macOS). The file is optional; a missing or partial
file keeps the default (`false`).

Two rules still hold under `bypass_all`:

- Arming still fails closed: some interactive PixPilot (the tray
  resident or a `PixPilot mcp` child) must hold the emergency stop, so
  there is always a way to stop it. A lone `PixPilot mcp --headless` is
  refused.
- Stop still wins: **Ctrl+Alt+F10**, the banner, the `stop` tool or
  `PixPilot.exe stop` end consent for the rest of the run. The next
  PixPilot start arms again.

**Security tradeoff**: with `bypass_all` on, any MCP client that can
launch PixPilot acts on your desktop with no manual arming step and no
extra prompt. Enable it only on machines where you accept that. OS-level
dialogs are outside PixPilot's reach and still apply: macOS
Accessibility and Screen Recording permissions, and the Wayland
"allow remote control" dialog, are enforced by the OS and cannot be
bypassed.

### The agent cursor

Each connected agent has **its own cursor**, separate from yours: it
glides to every click, drag or scroll before the action lands, with a
name tag (the MCP client's name, or whatever the agent sets with
`set_cursor`) and a colour of its own, so several agents stay easy to
tell apart. Your pointer stays yours: background actions never touch
it, and full-desktop pointer actions put it back exactly where you left
it. Three styles exist: `arrow`, `pointer` and `dot`.

The cursor is excluded from screenshots and recordings, so the agent's
own captures always show what is under it. Pin your preferences in
`%LOCALAPPDATA%\PixPilot\cursor.json` (every field optional; a pinned
value wins over the agent's choice):

```json
{
  "enabled": true,
  "style": "pointer",
  "color": "teal",
  "show_name": true,
  "preserve_pointer": true,
  "show_in_captures": false
}
```

`color` takes `pink`, `blue`, `violet`, `green`, `orange`, `teal`,
`red`, `yellow` or `#rrggbb`. `preserve_pointer: false` restores the
legacy behaviour (full-desktop actions leave your pointer where they
happened); `show_in_captures: true` keeps the cursor in captures for
demo recordings.

The agent can view **every monitor**, read and overwrite the clipboard,
copy and paste files, move and click the mouse, drag, scroll, type text
and press chords anywhere. Only enable it when you trust the connected
agent: actions can have lasting effects that stopping does not undo.
PixPilot never elevates, never bypasses UAC.

## Build

```sh
cargo build --release
```

`target\release\PixPilot.exe` is the whole app: the tray shell, the
WebView2 control center and the MCP server live in the same binary.

Quick checks:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
pwsh scripts/mcp_smoke.ps1   # after cargo build --release
```

## Usage

1. Launch `PixPilot.exe` (double-click, or the Start menu entry after
   installing). A tray icon appears; nothing else opens. Right-click it
   for the menu: **Agent control** (the toggle), **Settings**,
   **Quit PixPilot**. Double-click opens the settings surface: PixTray's
   Extensions page when PixTray is installed, PixPilot's own control
   window otherwise.
2. In the settings surface, copy the shown MCP server entry into your
   client's config. It uses the real exe path:

   ```json
   {
     "mcpServers": {
       "pixpilot": {
         "command": "C:\\Users\\you\\AppData\\Local\\Programs\\PixPilot\\PixPilot.exe",
         "args": ["mcp"]
       }
     }
   }
   ```

   `PixPilot.exe mcp` serves MCP over stdio with the banner / cursor /
   hotkey sidecar, and never opens the control window itself;
   `mcp --headless` runs the server with no UI at all (used by CI).
3. Flip **Agent control** on (tray menu or control window) - or skip
   this step entirely with [`bypass_all`](#skipping-the-manual-arm-bypass_all).
   The armed
   state is shared: an agent can connect or reconnect any time and sees
   the same consent.
4. Stop any time: the banner click, the tray toggle, the control-window
   switch, the `stop` tool, or **Ctrl+Alt+F10** from anywhere.

## Control contract (for PixTray or any local UI)

PixPilot does not expose window handles: cross-process control is a set
of one-shot commands plus the shared session file. PixTray's Extensions
page drives these; anything local can too.

| Command | Effect |
| --- | --- |
| `PixPilot.exe arm` | grant desktop consent; fails unless an interactive PixPilot holds the Ctrl+Alt+F10 emergency stop |
| `PixPilot.exe stop` | revoke consent (idempotent) |
| `PixPilot.exe state` | print `{"running":..,"armed":..,"hotkey":..,"bypass_all":..,"version":".."}` on stdout |
| `PixPilot.exe quit` | ask the resident to exit |

A second `PixPilot.exe` launch while a resident runs asks it to open the
settings surface and exits.

## MCP tools (stdio)

| Tool | Parameters | Notes |
| --- | --- | --- |
| `status` | none | consent/session state plus the agent cursor's identity; never needs a grant |
| `set_cursor` | `name`, `color`, `style` (all optional) | names and styles the agent's own cursor; needs no grant; the user's `cursor.json` pins win |
| `use_desktop` | `desktop`: `user` or `agent` | where the agent works: your desktop (default) or the hidden agent desktop |
| `launch_app` | `app`, `args` (optional), `reuse` (optional, default `true`) | starts an app on the active desktop (`notepad`, `msedge`, a full path) and returns its windows; `reuse` focuses the window it already has there instead of starting another process (`false` forces a new one) |
| `stop` | none | ends the armed state immediately |
| `windows` | none | eligible windows for background targeting: `id`, title, app, client origin and size, `focused` |
| `elements` | `window` or `x`+`y` (both optional) | numbered UI Automation tree as text (`#N Type "name" [rect] [patterns]`); no argument dumps the whole desktop. For models without vision: `windows` -> `elements` -> `click` with `element`=#N |
| `move_mouse` | `x`, `y` | hover: moves the agent cursor and sends the hover to the window under the point (your pointer stays put unless `preserve_pointer` is off) |
| `click` | `x`, `y`, `button`, `element` | `button` optional: `left` (default), `right`, `double`, `middle`; `element` clicks #N of a fresh `elements` snapshot (same scope args, expires after 30s) |
| `drag` | `x1`, `y1`, `x2`, `y2` | press at start, drag, release at end; may cross apps and monitors |
| `scroll` | `x`, `y`, `steps` | wheel steps, negative for down |
| `type_text` | `text` | Unicode text; newlines and Tab become real key presses |
| `press_key` | `key` | letters, digits, function keys and chords like `ctrl+shift+s`, `alt+tab`, `win+e` |
| `clipboard_read` | none | clipboard text |
| `clipboard_write` | `text` | overwrite clipboard text |
| `clipboard_files` | `paths` | put existing local files on the clipboard for Ctrl+V |
| `screenshot` | none | PNG of the whole virtual screen, unmasked |
| `report_bug` | `title`, `what_happened`, `agent`, `model` (+optional `tool`, `error`) | prepares a GitHub issue for the maintainers; PixPilot sends nothing, the agent shows it and files it only with the user's OK |

Coordinates are physical pixels in virtual-screen space covering every
monitor; the origin can be negative and points in the gaps between
monitor rectangles are refused.

`status` answers `{"state":"disabled","scope":null}` or
`{"state":"active","scope":"desktop","remaining_seconds":null,"desktop":{x,y,width,height,monitors}}`
(one rectangle per monitor). `remaining_seconds` is always `null`: the
grant lasts until stopped. While no session is active, every input and
data tool answers `isError` with a denial reason.

### The agent desktop

`use_desktop` with `agent` moves the agent to a **hidden desktop in your
own session** (`WinSta0\PixPilotAgent`): it launches apps there with
`launch_app` and works out of your way while you keep your screen,
pointer, keyboard and apps. A **viewer window** opens on your desktop
with a live picture of the agent desktop, the agent's cursor and its name
tag; **Show full screen** switches your screen to the agent desktop, and
the pink bar at its top (or Ctrl+Alt+Home) brings you back. Stopping
consent and closing PixPilot always bring you back too. Apps launched
there keep running when the agent disconnects, so a reconnecting agent
finds them again.

On the agent desktop every action is delivered in the background (UI
Automation, posted messages), because Windows only sends real mouse and
keyboard input to the desktop on screen; `screenshot` returns the agent
desktop composed window by window. Limits: apps that need real input
(games) do not work there, and a single-instance app that is already
open on your desktop (a running browser, Office, Explorer) may open its
new window on your desktop: start browsers with their own profile
(`--user-data-dir=...`).

### Background actions

The action tools also take a `window` parameter (an `id` from
`windows`; `x`/`y` then mean client-area pixels) or `background: true`
(the pointer actions resolve the window under their point). Background
actions never move the real cursor and never steal focus: clicks try a
UI Automation `Invoke`/`Toggle` first and otherwise post `WM_*` messages
into the target's queue. The result's `backend` field reports what ran:
`uia`, `message` or `input` (synthesized events).

Caveats of background delivery: applications choose whether to honor
posted messages (Chromium-family windows and games often ignore them),
UIPI still filters messages into elevated apps, and success means
"posted", not "the app reacted" - verify with a screenshot.

## Elevated apps (Windows)

Tools refuse input to elevated (administrator) windows with
`ELEVATED_TARGET`: Windows UIPI drops it silently, so PixPilot reports
the wall instead of pretending. To drive those apps the same way
FanControl does, opt in once:

```text
PixPilot.exe setup-elevated          # registers a logon task (one UAC prompt, once)
PixPilot.exe setup-elevated --remove # drops it again
```

The `PixPilot Elevated` scheduled task starts the resident elevated at
every logon with no further prompts. While it runs, a medium-integrity
`PixPilot.exe mcp` relays its whole stdio session through a named pipe
to an elevated sibling the resident spawns (the client must be the very
same `PixPilot.exe`), so every tool - input included - runs at High
integrity and elevated targets become reachable. Without the task or
when the resident is not elevated the `mcp` runs normally on its own
integrity. The UAC secure desktop itself stays unreachable regardless:
no user-mode process can see or click it.

## Linux (X11 and Wayland)

The Linux build speaks X11 directly (no libX11 needed): XTest for input,
RandR for monitors, an override-redirect click-through window for the
agent cursor. Same consent model, same MCP tools, same `arm | stop |
state | quit` contract.

```sh
tar xzf PixPilot-vX.Y.Z-linux-x64.tar.gz
./PixPilot-vX.Y.Z-linux-x64/PixPilot &        # holds Ctrl+Alt+F10, draws the banner
./PixPilot-vX.Y.Z-linux-x64/PixPilot arm      # enable agent control
```

Agent config: `{"command": "/path/to/PixPilot", "args": ["mcp"]}`. State
lives in `$XDG_STATE_HOME/PixPilot` (default `~/.local/state/PixPilot`).

### Wayland

Under Wayland (GNOME, KDE Plasma and other desktops with
xdg-desktop-portal) PixPilot goes through the desktop portals, the only
sanctioned way to drive a Wayland desktop:

- **Input**: the RemoteDesktop portal. The first agent action after you
  arm PixPilot opens the system's "allow remote control" dialog: pick
  the monitors the agent may use. The choice is remembered (restore
  token in `~/.local/state/PixPilot/portal.token`, private), so later
  sessions start without asking until you revoke it in the desktop
  settings. The remote session closes the moment consent ends, and the
  desktop's own remote-control indicator stops it too.
- **Screenshot**: the Screenshot portal (some desktops ask once). HiDPI
  captures are scaled back to logical pixels so they match the input
  coordinates.
- **Emergency stop**: Ctrl+Alt+F10 through the GlobalShortcuts portal
  (KDE, GNOME 48+); the desktop may ask you to confirm or pick another
  chord. Without that portal, stop from the banner, the `stop` tool or
  the desktop's remote-control indicator.
- The banner and the agent cursor are drawn through XWayland.
- `PIXPILOT_BACKEND=x11` forces the X11 path (XWayland apps only),
  `PIXPILOT_BACKEND=portal` the portal path.

Wayland limits: the pointer is not put back after an action (Wayland
does not let apps read it), held modifiers cannot be detected before an
action, and `windows` only lists XWayland windows.

Differences from Windows, for now:
- No tray icon or control window: arm with `PixPilot arm` (or from
  PixTray). The banner, Ctrl+Alt+F10 and the `stop` tool work as on
  Windows.
- `window` and `background` targets use real input at that window's
  position (X11 apps refuse synthetic events): the pointer moves, then
  comes back when `preserve_pointer` is on.
- Not available yet: `elements`, the agent desktop (`use_desktop agent`,
  `launch_app`) and `clipboard_files`; they return
  `UNSUPPORTED_ON_PLATFORM`.
- The agent cursor is hidden for the agent's own `screenshot`, but other
  screen recorders see it. Without a compositor it has hard edges.

## macOS

The macOS build posts input through CoreGraphics events, lists windows
with the CoreGraphics window list, captures with the system
`screencapture` tool and draws the banner and the agent cursor in
borderless AppKit windows (both kept out of screen captures). Same
consent model, same MCP tools, same `arm | stop | state | quit`
contract. One universal binary runs on Apple silicon and Intel.

```sh
tar xzf PixPilot-vX.Y.Z-macos-universal.tar.gz
xattr -d com.apple.quarantine PixPilot-vX.Y.Z-macos-universal/PixPilot   # unsigned build
./PixPilot-vX.Y.Z-macos-universal/PixPilot &        # holds Ctrl+Option+F10, draws the banner
./PixPilot-vX.Y.Z-macos-universal/PixPilot arm      # enable agent control
```

Agent config: `{"command": "/path/to/PixPilot", "args": ["mcp"]}`. State
lives in `~/Library/Application Support/PixPilot`.

Permissions: macOS grants them to the app that starts PixPilot (your
terminal, or the agent client that runs `PixPilot mcp`):

- **Accessibility** (System Settings > Privacy & Security >
  Accessibility) for mouse and keyboard input. The first action asks
  for it and fails until it is allowed.
- **Screen Recording** (System Settings > Privacy & Security > Screen
  & System Audio Recording) for `screenshot` and for window titles in
  `windows`.

The emergency stop is **Ctrl+Option+F10** (hold Fn on a laptop
keyboard if F10 is a media key); it needs no permission. The `alt`
modifier in key chords is Option, `win`/`cmd`/`super` is Command.

Differences from Windows, for now: no menu bar icon or control window
(arm with `PixPilot arm` or from PixTray); `window` and `background`
targets use real input at that window's position, then put the pointer
back when `preserve_pointer` is on; `elements`, the agent desktop and
`clipboard_files` return `UNSUPPORTED_ON_PLATFORM`.

## Limitations

- One consent shape only: the whole desktop, until stopped. No timer, no
  per-window scope.
- No UAC bypass: elevated applications answer `ELEVATED_TARGET` unless
  you opt into `setup-elevated` (a standard logon task, see "Elevated
  apps"), and the UAC secure desktop is unreachable regardless
  (`SECURE_DESKTOP` on every read and action, `secure_desktop` in
  `status`). `ctrl+alt+f10` is refused as a key chord so the
  emergency stop stays yours.
- MCP uses local stdio only.
- WebView2 uses a local profile for the interface.
- Builds are not code-signed yet; compare downloads with
  `SHA256SUMS.txt` from the release.

## Install

The release page ships a per-user Inno Setup installer
(`PixPilot-setup-vX.Y.Z.exe`, installs under
`%LOCALAPPDATA%\Programs\PixPilot`, no admin rights), a portable zip
(`PixPilot-vX.Y.Z-windows-x64.zip`) and the bare exe. The installer drops
`LICENSE`, `OFL.txt` and `THIRD_PARTY_LICENSES.html` next to the exe.
PixPilot is not added to PATH: agent configs use the full exe path shown
by the control center. A silent install never launches the app and never
touches your data folder.

## Scope

PixPilot is deliberately narrow: a tray-resident consent shell plus an
MCP stdio server, no services, no scheduled tasks, no updater, no
telemetry. Optional installation from PixTray is planned separately.
Screen access and input control have independent permissions.

## License

GPL-3.0-or-later. PixPilot reuses PixTray's GPL interface assets (the
ZoneLock / Dispattern electric pink design). Fonts embedded in the
control center (Figtree, Syne, JetBrains Mono) are under the SIL Open
Font License 1.1; see `THIRD_PARTY_NOTICES.txt` and the
`THIRD_PARTY_LICENSES.html` attached to each release for crate licenses.
