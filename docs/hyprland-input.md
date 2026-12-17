# Hyprland input (fork)

This fork adds pointer and keyboard injection for native Wayland sessions on
Hyprland, plus the safety surface DeskDive requires before it will act.

It is **off by default**. Enable it with:

```sh
DESKDIVE_WAYLAND_INPUT=1 deskdive mcp --session wayland
```

Build with `cargo build --release --features wayland`. Check the setup with
`DESKDIVE_WAYLAND_INPUT=1 deskdive doctor --session wayland`, which reports each
requirement below.

## What it uses

| Job | Mechanism |
|---|---|
| Move the pointer | Hyprland's request socket: `dispatch hl.dsp.cursor.move` (legacy `movecursor` as fallback) |
| Click, wheel, key chords | One virtual `uinput` device (`/dev/uinput`), given a US layout |
| Type text | `wtype` (any Unicode, independent of the layout) |
| Focus a window | Hyprland's request socket (`focus_window`: window id, exact title or class, or part of one) |
| Confirm dialog | `zenity`, owned by the compositor, not the model |
| Stop | `touch $XDG_RUNTIME_DIR/deskdive.stop` (bind it to a key) |
| Takeover | The cursor is polled; movement DeskDive did not cause pauses the session |

DeskDive finds the running Hyprland by itself, so it also works when an MCP
host launches it without `HYPRLAND_INSTANCE_SIGNATURE`. `wtype` is run with a
UTF-8 locale for the same reason.

Key chords use US key positions, so DeskDive sets a US layout on its own virtual
keyboard (`deskdive-virt-<pid>`) through Hyprland. Your keyboards keep their
layout, nothing is written to your config, and the setting is applied again
after a config reload. `?`, `+` or a lone `A` add Shift by themselves; in a
chord, `ctrl+A` means `ctrl+a`.

Hyprland does not finish the pointer event of a cursor jump, so a window would
not see the move yet, and GTK would drop the first wheel step after it. DeskDive
follows every jump with one pixel of real motion and back, which ends on the
same pixel.

Requirements: Hyprland, `grim`, `wtype`, `zenity`, `notify-send`, and write
access to `/dev/uinput` (a udev ACL or the `input` group).

## Safety model

* Destructive actions open a `zenity` Allow/Deny dialog. Deny, close, or no
  answer before the deadline cancels the action. While it is open the controller
  accepts no other action, and no DeskDive process presses or types anything.
  The dialog closes if DeskDive dies. After Allow, DeskDive waits 0.6 seconds for
  the dialog to fade and then acts only if the screen looks as it did before the
  question, so leave the window alone until the action happens.
* Shortcuts that close a window, a tab or an app count as destructive: `w` or
  `q` with Super/Cmd or Ctrl, and `F4` with Alt or Ctrl, whatever else is held.
  This goes by the usual meaning of the keys, so a shortcut you have bound to
  something else (or Ctrl+W deleting a word in a terminal) asks too, and a
  custom close shortcut on other keys does not.
* Stop hotkey. Copy `scripts/hyprland/deskdive-stop` and `deskdive-resume` onto
  your `PATH`, then bind the stop script (Hyprland Lua config):

  ```lua
  o.bind("SUPER + CTRL + ESCAPE", "Stop DeskDive", "deskdive-stop")
  ```

  A stop terminates the session: even observation is refused until the agent
  calls `session_resume` (after you agree). `deskdive-resume` clears a stale
  stop request and asks the controller to resume. Both reach every running
  DeskDive process, since an MCP host may start several.
* Moving the real mouse while DeskDive acts pauses the session. Slow movement
  adds up, so about 6 logical pixels in any direction are enough.
* Text is typed in runs of 20 characters. A stop, a takeover or a change of the
  focused window ends it after the current run, within about 0.15 seconds. A run
  is not cut short, because that would leave a key held down and repeating.

## Known gaps

* A pause or stop lives in the DeskDive process. If the MCP host restarts it, the
  new process starts ready. Claude Desktop restarts a server after any JSON-RPC
  error, so refused tool calls are reported as tool results with `isError`.
* An approved action is dropped, and the session paused, if anything on screen
  changed since the question was asked. A clock in the bar that changes minute in
  between is enough. Ask again.
* Physical **keyboard** and button takeover is not detected, and neither is
  double-Escape. Both need read access to `/dev/input`, which this fork does not
  open. Use the Stop hotkey.
* A character that is not on a US keyboard (`ñ`, `€`) cannot be part of a chord.
  Use `text` to type it.
* Typing runs at roughly 220 characters a second. Prefer the clipboard for long
  text.
* Hyprland moves the cursor when the focus jumps to another window. If that
  happens during an action for a reason DeskDive did not cause, it counts as a
  takeover and pauses the session.
* Annotations are not drawn; the overlay is only the safety surface. The full
  `wlr-layer-shell` HUD from upstream PR 9 would replace it.

## Provenance

Built on upstream `main` with upstream PR 6 (Hyprland monitors and focused
window) merged. Upstream PRs 9 (layer-shell HUD) and 84 (evdev takeover) were
reviewed and not merged: PR 9 targets an older overlay core and conflicts
heavily with current `main`.
