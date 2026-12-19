# PixPilot

An optional, standalone companion to [PixTray](https://github.com/OhLasFar/pixtray)
for explicitly user-authorized agent mouse and keyboard control on Windows.
PixTray itself gives agents eyes only: it never clicks and never types. PixPilot
is the separate, opt-in project that may eventually add hands, strictly behind
local user consent.

## Current status

Early prototype. The only thing implemented is a purely in-memory session
authorization model:

- Disabled by default: a fresh session authorizes nothing.
- Explicit local consent, scoped to a single target application and a time
  budget.
- Stop and revocation at any time, plus automatic expiry.
- Targets outside the granted scope are always denied.

Not implemented yet: real mouse or keyboard input, MCP transport, networking,
persistence, background services, or any platform integration. There is no
`unsafe` code and nothing runs without the user starting it.

## Build and test

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
```

Running the binary prints the prototype status:

```sh
cargo run
```

## Roadmap

- A separate MCP stdio server, independent of `pixtray mcp`, exposing agent
  input tools.
- Windows input injection (SendInput / UI Automation), always gated by an
  active consent session.
- An independent installer.
- Optional "Install from PixTray", signature/hash verified.
- Local consent is required separately from installation: installing PixPilot
  never grants input control by itself.
