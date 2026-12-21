# streamwm

A tiling window manager for the [river](https://isaacfreund.com/software/river)
Wayland compositor, written in Rust.

river is non-monolithic: it is a compositor and delegates *all* window
management to an external "window manager" client implementing the
`river-window-management-v1` protocol. `streamwm` is that client — it owns
layout, focus, tags, borders, keybindings, spawn, and (optionally) server-side
decorations.

## Features

- **Tags 1–9** unified across all outputs: each tag belongs to one output, is
  created on the output where it's first focused, and migrates to the first
  output when its output is removed.
- **Keybindings** via `river-xkb-bindings-v1`, with arbitrary command `spawn`
  actions.
- **Resize mode** (`Mod+r`): adjust the master/stack split with the arrow keys
  (`←`/`→`, or `h`/`l`), `Escape` to leave.
- **Floating windows** (toggle with `Mod+Shift+v`): drag with `Mod`+left-button,
  resize with `Mod`+right-button. Clicking or focusing one raises it; dropping
  it on another output moves it to the tag shown there.
- **Minimized windows** give up their tile and focus; `Mod+j`/`Mod+k` (or the
  socket's `focus_window`) brings them back.
- **Lid-switch / clamshell** handling via logind's `LidClosed` signal (D-Bus) and kernel display hotplug events, switching kanshi
  profiles on open/close and recovering the internal panel after undocking.
- **Status/control** over a JSON Unix socket
  (`$XDG_RUNTIME_DIR/streamwm-<display>.sock`), exposing focused output,
  active/occupied tag masks, and windows.
- **Push subscriptions**: a client can send `{"cmd":"subscribe"}` to receive the
  current snapshot immediately and a new one whenever it changes, instead
  of polling `get_status`. Delivery converges on the newest state, so a slow
  consumer never blocks the WM or accumulates a backlog.

## Architecture

- `src/connection.rs` — Wayland connection, registry, and the
  manage/render double-buffered event loop.
- `src/protocols.rs` — proc-macro-generated bindings for river's protocols
  (via `wayland-scanner`).
- `src/state.rs` — the data model (outputs, seats, windows, tags).
- `src/events.rs` — window/output/seat event dispatch.
- `src/wm/layout.rs` — tiling layout; `src/wm/spawn.rs` — command spawning.
- `src/bindings.rs` — keybindings and actions.
- `src/status.rs` — the JSON socket server.
- `src/lid.rs` — lid/output topology tracking and recovery.

Detailed river/Wayland sequence notes live in
[`docs/wayland-compatibility.md`](docs/wayland-compatibility.md).

## Build

```
cargo build --release     # or
nix build .#default
```

## Configuration

streamwm reads a TOML config. The path is taken from the first CLI argument,
defaulting to `/etc/streamwm/config.toml` if none is given. The `dotfiles` repo
generates this config (at `~/.config/streamwm/config.toml`) and the river
`init` script from Nix, and passes the path explicitly. See `src/config.rs`
for the full schema.

To keep certain windows out of the tiling layout (password prompts,
calculators, the small Google Meet in-call window, etc.), list their app ids in
`floating_app_ids`:

```toml
floating_app_ids = [
  "polkit-gnome-authentication-agent-1",
  "org.gnome.Calculator",
  "google-meet",
]
```

Entries in `[[bindings]]` replace a default binding on the same keys.

The master/stack split and resize-step are also configurable:

```toml
master_fraction = 0.55   # master window width fraction (0.1..=0.9)
resize_step = 0.05       # amount changed per resize-mode arrow key
```

When lid handling is enabled, streamwm itself takes logind's low-level
`handle-lid-switch` inhibitor over D-Bus and reads lid state from logind's
`LidClosed` property. This prevents unplugging a dock with the lid closed from
suspending the machine before streamwm can switch outputs. The session remains
responsible for its desired suspend policy.
