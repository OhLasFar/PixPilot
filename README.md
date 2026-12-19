# PixPilot

An optional, standalone companion to [PixTray](https://github.com/OhLasFar/pixtray)
for explicitly user-authorized agent mouse and keyboard control on Windows.
PixTray gives agents eyes only: it never clicks and never types. PixPilot is
the separate, opt-in project that adds hands, strictly behind local,
time-boxed, per-window user consent.

Windows x64 with the Microsoft Edge WebView2 Runtime. Interface in English
and French. [Download the latest Windows release](https://github.com/OhLasFar/PixPilot/releases/latest).

## Consent model

PixPilot never grants control on its own. A session exists only when every
one of these holds at once:

- an agent client is connected over MCP,
- the local user picked one target window and a time budget
  (1, 5 or 15 minutes) in the control-center window,
- the user read the risk summary and ticked the explicit consent box,
- the emergency stop hotkey **Ctrl+Alt+F10** is registered (granting stays
  locked without it).

The session ends on expiry, **Stop now**, Ctrl+Alt+F10 or closing PixPilot.
While another window has focus, input is blocked. Bringing the target back
to the foreground can allow input again until the session ends.

Only authorize a window you trust. Actions in that window can have effects
outside it. For example, an agent could run commands in a terminal or send
messages from a chat app. Stopping the session does not undo those actions.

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
window, selects that sample through the consent UI, exercises all eight
tools and checks that input is denied after stopping.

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
4. Pick the target window, pick the time limit, press **Grant control**,
   read the summary, tick the consent box, confirm.
5. Watch the countdown. Stop any time with the **Stop now** button or
   **Ctrl+Alt+F10** from anywhere.

## MCP tools (stdio)

| Tool | Parameters | Notes |
| --- | --- | --- |
| `status` | none | consent/session state; never needs a grant |
| `stop` | none | ends the active session immediately |
| `move_mouse` | `x`, `y` | move inside the client area |
| `click` | `x`, `y`, `button` | `button` optional: `left` (default), `right`, `double` |
| `drag` | `x1`, `y1`, `x2`, `y2` | press at start, drag, release at end |
| `scroll` | `x`, `y`, `steps` | 1 to 120 wheel steps, negative for down |
| `type_text` | `text` | Unicode text, 512 UTF-16 code units max |
| `press_key` | `key` | a single named key; no arbitrary combos |

Coordinates are physical pixels relative to the target window's client
area, not the screen and not logical DPI units. While no session is
active, every input tool answers `isError` with a denial reason.

## Limitations

- One foreground target window per session; no global desktop control.
- `press_key` sends single named keys only: no arbitrary shortcut chords,
  so an agent cannot emit Ctrl+Alt+F10, Alt+F4 or Win combos.
- `type_text` rejects control characters. Use `press_key` for Enter or Tab.
- No MCP tools for clipboard access, file drops or screenshots.
- MCP uses local stdio only.
- Consent is never saved. WebView2 uses a local profile for the interface.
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
