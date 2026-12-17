# Hyprland input (fork)

This fork adds pointer and keyboard injection for native Wayland sessions on
Hyprland, plus the safety surface DeskDive requires before it will act.

It is **off by default**. Enable it with:

```sh
DESKDIVE_WAYLAND_INPUT=1 deskdive mcp --session wayland
```

Build with `cargo build --release --features wayland`.

## What it uses

| Job | Mechanism |
|---|---|
| Move the pointer | Hyprland's request socket: `dispatch hl.dsp.cursor.move` (legacy `movecursor` as fallback) |
| Click, wheel, key chords | One virtual `uinput` device (`/dev/uinput`, US-layout key codes) |
| Type text | `wtype` (any Unicode, independent of the layout) |
| Confirm dialog | `zenity`, owned by the compositor, not the model |
| Stop | `touch $XDG_RUNTIME_DIR/deskdive.stop` (bind it to a key) |
| Takeover | The cursor is polled; movement DeskDive did not cause pauses the session |

DeskDive finds the running Hyprland by itself, so it also works when an MCP
host launches it without `HYPRLAND_INSTANCE_SIGNATURE`. `wtype` is run with a
UTF-8 locale for the same reason.

Requirements: Hyprland, `grim`, `wtype`, `zenity`, `notify-send`, and write
access to `/dev/uinput` (a udev ACL or the `input` group).

## Safety model

* Destructive actions open a `zenity` Allow/Deny dialog. Deny, close, or no
  answer before the deadline cancels the action. While it is open the controller
  accepts no other action.
* Stop hotkey. Copy `scripts/hyprland/deskdive-stop` and `deskdive-resume` onto
  your `PATH`, then bind the stop script (Hyprland Lua config):

  ```lua
  o.bind("SUPER + CTRL + ESCAPE", "Stop DeskDive", "deskdive-stop")
  ```

  A stop terminates the session: even observation is refused until the agent
  calls `session_resume` (after you agree). `deskdive-resume` clears a stale
  stop request and asks the controller to resume.
* Moving the real mouse pauses the session.

## Known gaps

* Physical **keyboard** and button takeover is not detected, and neither is
  double-Escape. Both need read access to `/dev/input`, which this fork does not
  open. Use the Stop hotkey.
* Chords and single keys use US-layout key codes. Typed text is unaffected.
* Annotations are not drawn; the overlay is only the safety surface. The full
  `wlr-layer-shell` HUD from upstream PR 9 would replace it.

## Provenance

Built on upstream `main` with upstream PR 6 (Hyprland monitors and focused
window) merged. Upstream PRs 9 (layer-shell HUD) and 84 (evdev takeover) were
reviewed and not merged: PR 9 targets an older overlay core and conflicts
heavily with current `main`.
