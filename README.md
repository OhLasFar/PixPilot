# PixPilot

An optional, standalone companion to [PixTray](https://github.com/OhLasFar/pixtray)
for explicitly user-authorized agent mouse and keyboard control on Windows.
PixTray gives agents eyes only: it never clicks and never types. PixPilot is
the separate, opt-in project that adds hands, strictly behind local user
consent scoped to one window or, deliberately, to the whole desktop.

Windows x64 with the Microsoft Edge WebView2 Runtime. Interface in English
and French. [Download the latest Windows release](https://github.com/OhLasFar/PixPilot/releases/latest).

## Consent model

PixPilot never grants control on its own. A session exists only when every
one of these holds at once:

- an agent client is connected over MCP,
- the local user picked a scope (**One window** or **Full desktop**) and a
  time budget (1, 5 or 15 minutes, or **Until stopped**) in the
  control-center window,
- the user read the risk summary and ticked the explicit consent box,
- the emergency stop hotkey **Ctrl+Alt+F10** is registered (granting stays
  locked without it).

The session ends on expiry, **Stop now**, Ctrl+Alt+F10, closing PixPilot or
the client disconnecting. Consent is never saved: every start comes back to
the default **One window** scope with nothing granted.

### One window (default)

Input is limited to the client area of the single chosen window, and only
while it stays in the foreground. While another window has focus, input is
blocked. Bringing the target back to the foreground can allow input again
until the session ends.

Only authorize a window you trust. Actions in that window can have effects
outside it. For example, an agent could run commands in a terminal or send
messages from a chat app. Stopping the session does not undo those actions.

### Full desktop

The stronger scope. The agent can view **every monitor**, including private
data, read and overwrite the clipboard, copy and paste files, switch apps,
type shortcuts, run commands, send messages and change or delete files.
Granting it asks for the same single local confirmation with a fuller
warning, then the control window minimizes itself and a pink banner stays
on top for the whole session. Click the banner to stop control, or
right-click it to move it to the opposite corner.

Control ends the moment the session ends (Stop, Ctrl+Alt+F10, expiry or
client disconnect). The effects of what the agent already did may persist.
PixPilot never elevates, never bypasses UAC and grants only ever come from
this local window.

## Build

```sh
cargo build --release
```

`target\release\PixPilot.exe` is the whole app: the WebView2 control center
and the MCP server live in the same process.

Quick checks:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
pwsh scripts/mcp_smoke.ps1   # after cargo build --release
```

For an opt-in interactive check, leave the mouse and keyboard idle on a
test desktop. The following command opens PixPilot and a temporary sample
window, selects that sample through the consent UI, exercises the
window-scoped tools and checks that input is denied after stopping.

```powershell
powershell.exe -NoProfile -File scripts/window_smoke.ps1 -Exe "$PWD\target\release\PixPilot.exe"
```

## Usage

1. Launch `PixPilot.exe` (double-click, or the Start menu entry after
   installing). The control center opens.
2. Copy the shown MCP server entry into your client's config. It uses the
   real exe path:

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

   `PixPilot.exe mcp` serves MCP over stdio; `mcp --headless` runs the
   server without opening the window (used by the smoke test).
3. Close the setup window and restart the client. It opens a new
   PixPilot window. Once connected, the control center unlocks the
   session card.
4. Pick **One window** (default) or **Full desktop**. For a window, pick
   the target. Pick the time limit (**Until stopped**, 1, 5 or
   15 minutes), press the grant button, read the summary, tick the
   consent box, confirm. A desktop grant minimizes the window and leaves
   a pink banner on top.
5. Watch the countdown (or **Until stopped**). Stop any time with the
   **Stop now** button or **Ctrl+Alt+F10** from anywhere.

## MCP tools (stdio)

| Tool | Parameters | Notes |
| --- | --- | --- |
| `status` | none | consent/session state; never needs a grant |
| `stop` | none | ends the active session immediately |
| `move_mouse` | `x`, `y` | move the pointer |
| `click` | `x`, `y`, `button` | `button` optional: `left` (default), `right`, `double`; desktop also `middle` |
| `drag` | `x1`, `y1`, `x2`, `y2` | press at start, drag, release at end; a desktop grant may cross apps and monitors |
| `scroll` | `x`, `y`, `steps` | window: 1 to 120 wheel steps, negative for down; desktop: any nonzero count |
| `type_text` | `text` | window: Unicode, 512 UTF-16 units max, no control chars; desktop: uncapped, newlines and Tab become real key presses |
| `press_key` | `key` | window grant: a single named key; desktop grant also accepts letters, digits, function keys and chords like `ctrl+shift+s`, `alt+tab`, `win+e` |
| `clipboard_read` | none | desktop grant only: clipboard text |
| `clipboard_write` | `text` | desktop grant only: overwrite clipboard text |
| `clipboard_files` | `paths` | desktop grant only: put existing local files on the clipboard for Ctrl+V |
| `screenshot` | none | desktop grant only: PNG of the whole virtual screen, unmasked |

Coordinates are physical pixels. With a window grant they are relative to
the target window's client area and guarded by bounds, hit-testing and
foreground checks. With a desktop grant they are virtual-screen
coordinates covering every monitor, whose origin can be negative; points
in the gaps between monitor rectangles are refused.

`status` answers `{"state":"disabled","scope":null}` or
`{"state":"active","scope":"window"|"desktop","remaining_seconds":…}`
plus either the authorized `window` and its `client` size or the
`desktop` bounds `{x,y,width,height,monitors}` (one rectangle per
monitor). `remaining_seconds` is `null` for an "until stopped" grant.
While no session is active, every input and data tool answers `isError`
with a denial reason.

## Limitations

- One scope per session: a single foreground window, or the whole desktop.
- Window grant: `press_key` sends single named keys only (no chords), and
  `type_text` rejects control characters. Use `press_key` for Enter or
  Tab.
- `clipboard_read`, `clipboard_write`, `clipboard_files` and `screenshot`
  exist only under a desktop grant.
- No OS elevation and no UAC bypass: elevated applications stay out of
  reach, and `ctrl+alt+f10` is refused in every mode so the emergency
  stop stays yours.
- MCP uses local stdio only.
- Consent is never saved; the desktop scope is never remembered.
  WebView2 uses a local profile for the interface.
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

PixPilot is deliberately narrow: an MCP stdio server plus a local consent
UI, one process, no services, no scheduled tasks, no updater, no
telemetry. Optional installation from PixTray is planned separately.
Screen access and input control have independent permissions.

## License

GPL-3.0-or-later. PixPilot reuses PixTray's GPL interface assets (the
ZoneLock / Dispattern electric pink design). Fonts embedded in the
control center (Figtree, Syne, JetBrains Mono) are under the SIL Open
Font License 1.1; see `THIRD_PARTY_NOTICES.txt` and the
`THIRD_PARTY_LICENSES.html` attached to each release for crate licenses.
