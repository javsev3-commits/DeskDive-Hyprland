#!/usr/bin/env python3
"""MCP stdio server: see and control a Hyprland/Wayland desktop, with safety rails.

Tools: screenshot, mouse_move, click, type_text, press_key, scroll,
       session_status, session_stop, session_resume.
Backends: grim (capture), hyprctl (cursor placement), ydotool (clicks/scroll),
          wtype (typing/keys), zenity (confirmation dialogs).

Safety rails
  * Kill switch: `wlc-stop` (or the session_stop tool) creates a stop file;
    every action is refused until `wlc-resume` / session_resume.
  * Takeover detection: if the real pointer is not where the last action left it
    (deadband below), the session pauses itself, like DeskDive.
  * Confirmation: destructive-looking actions, or anything the caller marks
    `destructive: true`, open a blocking zenity dialog. The server is single
    threaded, so no action (including a click on the dialog) can run while it is
    open, and it also refuses to act while DeskDive's dialog is open. No answer
    within the timeout counts as "No".
  * Typing is sent in short pieces and ends at once on a stop, a takeover or a
    change of the focused window.
  * Every action is appended to ~/.local/state/wayland-control/actions.log.
Coordinates are normalized 0..1 over the focused monitor.
"""
import base64, glob, json, os, re, subprocess, sys, time


class Refused(Exception):
    """An action that was not carried out, with the reason for the caller."""


RUNTIME = os.environ.get("XDG_RUNTIME_DIR") or "/run/user/%d" % os.getuid()
ENV = dict(os.environ)
ENV.setdefault("XDG_RUNTIME_DIR", RUNTIME)
ENV.setdefault("WAYLAND_DISPLAY", "wayland-1")
ENV["LC_ALL"] = "C.UTF-8"  # wtype rejects non-ASCII text under a scrubbed C locale
ENV["YDOTOOL_SOCKET"] = RUNTIME + "/.ydotool_socket"

STOP_FILE = os.path.join(RUNTIME, "wayland-control.stop")
LOG_DIR = os.path.expanduser("~/.local/state/wayland-control")
LOG_FILE = os.path.join(LOG_DIR, "actions.log")
DEADBAND_PX = 40          # logical pixels of pointer drift that count as user input
CONFIRM_TIMEOUT = 60      # seconds before an unanswered dialog counts as "No"
CONFIRM_TITLES = ("wayland-control: confirm action", "DeskDive: confirm action")
TEXT_CHUNK = 20           # characters typed between stop, takeover and focus checks
BTN = {"left": "0xC0", "right": "0xC1", "middle": "0xC2"}

expected_pos = None       # where we last left the pointer
os.makedirs(LOG_DIR, exist_ok=True)


def run(cmd, **kw):
    try:
        return subprocess.run(cmd, env=ENV, capture_output=True, **kw)
    except FileNotFoundError:
        raise Refused("%s is not installed or not on PATH; nothing was done." % cmd[0])


def must(cmd):
    """Run a command that acts on the desktop; a failure is never reported as done."""
    r = run(cmd)
    if r.returncode != 0:
        why = (r.stderr or r.stdout).decode(errors="replace").strip() or "exit code %d" % r.returncode
        if cmd[0] == "ydotool":
            why += " (is ydotoold running?)"
        raise Refused("%s failed: %s" % (cmd[0], why))
    return r


def hypr(query):
    return json.loads(run(["hyprctl", "-j", query]).stdout or "null")


def dispatch(lua):
    out = run(["hyprctl", "dispatch", lua]).stdout.decode(errors="replace").strip()
    if out != "ok":
        raise Refused("Hyprland refused %s: %s" % (lua, out))


def active_window():
    return (hypr("activewindow") or {}).get("address")


def log(event, **kw):
    with open(LOG_FILE, "a") as f:
        f.write(json.dumps({"t": time.strftime("%F %T"), "event": event, **kw}) + "\n")


def monitor():
    mons = json.loads(run(["hyprctl", "monitors", "-j"]).stdout)
    m = next((x for x in mons if x.get("focused")), mons[0])
    sc = m.get("scale", 1) or 1
    w, h = m["width"], m["height"]
    if m.get("transform", 0) % 2:
        w, h = h, w
    return m["x"], m["y"], w / sc, h / sc, m["name"]


def cursor():
    out = run(["hyprctl", "cursorpos"]).stdout.decode().strip()
    x, y = (float(v) for v in out.split(","))
    return x, y


def goto(x, y):
    mx, my, w, h, _ = monitor()
    # Stay on this monitor: 1.0 would otherwise land on the next one.
    goto_px(min(int(mx + float(x) * w), int(mx + w) - 1), min(int(my + float(y) * h), int(my + h) - 1))


def goto_px(px, py):
    global expected_pos
    dispatch("hl.dsp.cursor.move({ x = %d.5, y = %d.5 })" % (px, py))
    # Hyprland does not end the pointer event of a jump, so GTK apps drop a wheel
    # step that follows. Real motion ends it: one pixel and back, from the middle
    # of the pixel so the cursor stays on it.
    step = nudge(px)
    for d in (step, -step):
        must(["ydotool", "mousemove", "-x", str(d), "-y", "0"])
    expected_pos = cursor()


def nudge(px):
    """Which way to step off column px without leaving its monitor."""
    return 1 if any(0 <= px - m["x"] < 4 for m in hypr("monitors")) else -1


def dialog_starting():
    """A dialog's process runs some 0.2 s before its window appears."""
    for path in glob.glob("/proc/[0-9]*/cmdline"):
        try:
            args = open(path, "rb").read().decode(errors="replace").split("\0")
        except OSError:
            continue
        if any("--title=" + t in args for t in CONFIRM_TITLES):
            return True
    return False


def guard():
    """Refuse to act if stopped, or if the user has taken over the pointer."""
    global expected_pos
    if os.path.exists(STOP_FILE):
        raise Refused("STOPPED: kill switch is on. Ask the user to run `wlc-resume`, then call session_resume.")
    if expected_pos is None:
        expected_pos = cursor()  # watch from the first action, even if it only types
    else:
        cx, cy = cursor()
        if abs(cx - expected_pos[0]) > DEADBAND_PX or abs(cy - expected_pos[1]) > DEADBAND_PX:
            open(STOP_FILE, "w").write("user input detected\n")
            log("auto_pause", reason="pointer moved by user", expected=expected_pos, actual=[cx, cy])
            raise Refused("PAUSED: you moved the mouse, so automation stopped. Ask the user to confirm, then call session_resume.")
    if dialog_starting() or any(c["title"] in CONFIRM_TITLES for c in clients()):
        raise Refused("a confirmation dialog is open; only the user may answer it. Nothing was done.")


DANGEROUS_TEXT = re.compile(
    r"(\brm\s+-\w*[rf]|\bsudo\b|\bmkfs\b|\bdd\s+if=|\bshutdown\b|\bpoweroff\b|\breboot\b|"
    r"\bpacman\s+-\w*R|\bdrop\s+(table|database)\b|\bchmod\s+-R\b|\bchown\s+-R\b|>\s*/dev/|\bformat\b)", re.I)
DANGEROUS_CHORDS = [
    {"alt", "f4"}, {"ctrl", "shift", "delete"}, {"shift", "delete"}, {"ctrl", "delete"},
    {"super", "q"}, {"super", "shift", "q"}, {"super", "shift", "e"}, {"ctrl", "alt", "delete"},
    {"ctrl", "q"}, {"ctrl", "w"}, {"super", "w"},
]


def confirm(summary):
    """Blocking yes/no dialog. Returns True only on an explicit Yes."""
    global expected_pos
    log("confirm_request", summary=summary)
    before = active_window()
    r = run(["zenity", "--question", "--title=wayland-control: confirm action",
             "--text=Claude wants to do this on your desktop:\n\n%s\n\nAllow it?" % summary,
             "--ok-label=Allow", "--cancel-label=Deny", "--default-cancel",
             "--timeout=%d" % CONFIRM_TIMEOUT, "--width=420"])
    ok = r.returncode == 0
    log("confirm_result", allowed=ok)
    if not ok:
        raise Refused("DENIED: the user did not approve this action (%s)." % summary)
    if os.path.exists(STOP_FILE):
        raise Refused("STOPPED: kill switch is on. Nothing was done.")
    # Answering the dialog moved the mouse and the focus. Neither is a takeover,
    # but the approved keys must reach the window they were approved for.
    expected_pos = cursor()
    if before and active_window() != before:
        dispatch('hl.dsp.focus({ window = "address:%s" })' % before)
        time.sleep(0.1)
        if active_window() != before:
            raise Refused("the window this was approved for is no longer focused; nothing was done.")
        expected_pos = cursor()


def clients():
    return [c for c in json.loads(run(["hyprctl", "clients", "-j"]).stdout) if c.get("mapped") and not c.get("hidden")]


def find_window(q):
    """Match by address, exact class, or case-insensitive substring of class/title."""
    q = str(q).lower()
    cs = clients()
    for c in cs:
        if c["address"].lower() == q:
            return c
    hits = [c for c in cs if q == c["class"].lower()] or [c for c in cs if q in c["class"].lower() or q in c["title"].lower()]
    if not hits:
        raise Refused("no window matches %r; call list_windows" % q)
    if len(hits) > 1:
        names = "; ".join("%s: %s" % (c["class"], c["title"][:40]) for c in hits[:6])
        raise Refused("%d windows match %r (%s); use the address from list_windows" % (len(hits), q, names))
    return hits[0]


def on_screen(c, mons):
    """Whether a window's workspace is the one its monitor shows."""
    return any(c["workspace"]["id"] in (m["activeWorkspace"].get("id"), m["specialWorkspace"].get("id")) for m in mons)


def covering(c, px, py):
    """A window that would take a click meant for `c` at (px, py), if any."""
    mons = hypr("monitors")
    special = {m["specialWorkspace"].get("id") for m in mons} - {0, None}
    for o in clients():
        (x, y), (w, h) = o["at"], o["size"]
        if o["address"] == c["address"] or not on_screen(o, mons) or not (x <= px < x + w and y <= py < y + h):
            continue
        above = o["workspace"]["id"] in special and c["workspace"]["id"] not in special
        # `c` was raised first, so among floating windows only a pinned one stays above.
        above |= (o["floating"] and not c["floating"]) or (o["pinned"] and not c["pinned"])
        above |= bool(o["fullscreen"]) and not c["fullscreen"] and not c["floating"]
        if above:
            return o
    return None


def bring_forward(c):
    """Focus and raise a window, wherever it is. Returns its current geometry."""
    global expected_pos
    dispatch('hl.dsp.focus({ window = "address:%s" })' % c["address"])
    if c["floating"]:
        dispatch("hl.dsp.window.bring_to_top()")
    time.sleep(0.1)  # switching workspace can move and resize it
    expected_pos = cursor()  # Hyprland may warp the cursor along with the focus
    now = find_window(c["address"])
    if active_window() != c["address"]:
        raise Refused("could not focus %s; nothing was clicked" % c["class"])
    return now


def list_windows(a):
    focused = active_window()
    rows = []
    for c in clients():
        rows.append("%s%s | class=%s | title=%s | workspace=%s | at=%s size=%s" % (
            "*" if c["address"] == focused else " ", c["address"], c["class"], c["title"][:70], c["workspace"]["name"], c["at"], c["size"]))
    return [{"type": "text", "text": "* = focused. Positions are logical pixels.\n" + "\n".join(rows)}]


def focus_window(a):
    guard()
    c = find_window(a["window"])
    bring_forward(c)
    log("focus", window=c["address"], cls=c["class"])
    return [{"type": "text", "text": "focused %s (%s)" % (c["class"], c["title"][:60])}]


def click_window(a):
    """Click at coordinates relative to a window (0..1 inside the window)."""
    guard()
    c = find_window(a["window"])
    b, n = buttons(a)
    if a.get("destructive"):
        confirm("%s-click x%d in window %s (%s) - marked destructive: %s" % (b, n, c["class"], c["title"][:40], a.get("reason", "no reason given")))
    c = bring_forward(c)
    (x, y), (w, h) = c["at"], c["size"]
    px, py = x + min(int(float(a["x"]) * w), w - 1), y + min(int(float(a["y"]) * h), h - 1)
    over = covering(c, px, py)
    if over:
        raise Refused("%s (%s) covers that point of %s; nothing was clicked" % (over["class"], over["title"][:40], c["class"]))
    goto_px(px, py)
    press(b, n)
    log("click_window", window=c["address"], x=a["x"], y=a["y"], button=b, count=n, destructive=bool(a.get("destructive")))
    return [{"type": "text", "text": "clicked %s x%d in %s" % (b, n, c["class"])}]


def png(out, what):
    if out.returncode != 0 or not out.stdout:
        raise Refused("could not capture %s: %s" % (what, out.stderr.decode(errors="replace").strip()))
    return {"type": "image", "data": base64.b64encode(out.stdout).decode(), "mimeType": "image/png"}


def screenshot_window(a):
    c = find_window(a["window"])
    mons = hypr("monitors")
    sc = next((m["scale"] for m in mons if m["id"] == c["monitor"]), 1) or 1
    s = min(sc, int(a.get("max_width", 1000)) / max(1, c["size"][0]))
    # Capture the window itself, so one that is covered or on another workspace
    # does not come out as a picture of whatever is on screen there.
    shot = run(["grim", "-T", str(c.get("stableId", "")), "-s", "%.4f" % s, "-t", "png", "-"])
    if shot.returncode != 0:
        if not on_screen(c, mons):
            raise Refused("%s is on workspace %s, which is not on screen; focus_window it first" % (c["class"], c["workspace"]["name"]))
        geo = "%d,%d %dx%d" % (*c["at"], *c["size"])
        shot = run(["grim", "-g", geo, "-s", "%.4f" % s, "-t", "png", "-"])
    return [png(shot, c["class"]),
            {"type": "text", "text": "window %s; click_window coordinates are 0..1 inside this image" % c["class"]}]


def screenshot(a):
    # Only the focused monitor, because that is what click coordinates refer to.
    _, _, w, _, name = monitor()
    sc = next((m["scale"] for m in hypr("monitors") if m["name"] == name), 1) or 1
    s = min(sc, int(a.get("max_width", 1280)) / max(1, w))
    return [png(run(["grim", "-o", name, "-s", "%.4f" % s, "-t", "png", "-"]), name),
            {"type": "text", "text": f"monitor {name}; coordinates for other tools are normalized 0..1 (x right, y down)"}]


def buttons(a):
    b, n = a.get("button", "left"), int(a.get("count", 1))
    if b not in BTN or not 1 <= n <= 5:
        raise Refused("button must be left, right or middle and count 1 to 5")
    return b, n


def press(b, n):
    for _ in range(n):
        if os.path.exists(STOP_FILE):
            raise Refused("STOPPED: kill switch is on.")
        must(["ydotool", "click", BTN[b]])


def mouse_move(a):
    guard()
    goto(a["x"], a["y"])
    log("move", x=a["x"], y=a["y"])
    return [{"type": "text", "text": "moved"}]


def click(a):
    guard()
    b, n = buttons(a)
    if a.get("destructive"):
        confirm("%s-click x%d at (%.2f, %.2f) - marked destructive: %s" % (b, n, a["x"], a["y"], a.get("reason", "no reason given")))
    goto(a["x"], a["y"])
    press(b, n)
    log("click", x=a["x"], y=a["y"], button=b, count=n, destructive=bool(a.get("destructive")))
    return [{"type": "text", "text": f"clicked {b} x{n}"}]


def type_text(a):
    guard()
    t = a["text"]
    if a.get("destructive") or DANGEROUS_TEXT.search(t) or "\n" in t or "\r" in t:
        confirm("type: %r - %s" % (t[:200], a.get("reason", "contains a command/newline or risky keyword")))
    target, done = active_window(), 0
    try:
        while done < len(t):
            if done:
                guard()
                if active_window() != target:
                    raise Refused("the focused window changed")
            type_chunk(t[done:done + TEXT_CHUNK])
            done += TEXT_CHUNK
    except Refused as e:
        log("type", chars=len(t), preview=t[:60], stopped_after=done, why=str(e))
        raise Refused("typing ended after about %d of %d characters: %s" % (done, len(t), e)) if done else e
    log("type", chars=len(t), preview=t[:60])
    return [{"type": "text", "text": "typed"}]


def type_chunk(text):
    """Type one short piece. It is never killed: ending wtype between a press and
    its release leaves the key down, and the window goes on repeating it."""
    must(["wtype", "--", text])


# One spelling per key, so the risky-chord check cannot be missed by an alias.
MODS = {"ctrl": "ctrl", "shift": "shift", "alt": "alt", "super": "logo"}
ALIAS = {"control": "ctrl", "meta": "super", "logo": "super", "win": "super", "cmd": "super", "del": "delete",
         "enter": "return", "esc": "escape", "arrowup": "up", "arrowdown": "down", "arrowleft": "left", "arrowright": "right",
         "page_up": "pageup", "page_down": "pagedown"}
# XKB keysym names where they differ from the plain name.
KEYSYM = {"return": "Return", "escape": "Escape", "delete": "Delete", "tab": "Tab", "backspace": "BackSpace", "insert": "Insert",
          "home": "Home", "end": "End", "up": "Up", "down": "Down", "left": "Left", "right": "Right", "pageup": "Prior",
          "pagedown": "Next", "menu": "Menu", "print": "Print", "plus": "plus", "minus": "minus"}


def canonical(key):
    k = key if len(key) == 1 else key.lower()
    return ALIAS.get(k, k)


def keysym(key):
    """The name wtype expects for the last key of a chord."""
    if len(key) == 1:
        # By code point: wtype ignores case in names, so "A" would type "a".
        return "U%04X" % ord(key)
    if re.fullmatch(r"f([1-9]|1\d|2[0-4])", key):
        return key.upper()
    return KEYSYM.get(key, key)


def chord_command(chord):
    """wtype arguments for a chord: every key but the last is a modifier."""
    keys = [canonical(str(k)) for k in chord]
    if not keys or not all(keys):
        raise Refused("empty key chord")
    *mods, last = keys
    if last in MODS:
        mods, last = keys, None
    bad = [m for m in mods if m not in MODS]
    if bad:
        raise Refused("%s is not a modifier; use ctrl, shift, alt or super before the key" % bad[0])
    if last and len(last) == 1 and mods:
        last = last.lower()  # ctrl+A names the A key, as in every menu
    cmd = ["wtype"]
    for m in mods:
        cmd += ["-M", MODS[m]]
    if last:
        cmd += ["-k", keysym(last)]
    for m in reversed(mods):
        cmd += ["-m", MODS[m]]
    return cmd


def press_key(a):
    guard()
    chord = a["chord"]
    cmd = chord_command(chord)
    norm = {canonical(str(k)).lower() for k in chord}
    if a.get("destructive") or any(d <= norm for d in DANGEROUS_CHORDS):
        confirm("key chord: %s - %s" % ("+".join(chord), a.get("reason", "can close windows or delete data")))
    must(cmd)
    log("key", chord=chord)
    return [{"type": "text", "text": "pressed"}]


def scroll(a):
    guard()
    if "x" in a and "y" in a:
        goto(a["x"], a["y"])
    # ydotool wheel: negative = down. The tool contract is positive = down.
    must(["ydotool", "mousemove", "-w", "-x", "0", "-y", str(-int(a["delta"]))])
    log("scroll", delta=a["delta"])
    return [{"type": "text", "text": "scrolled"}]


def session_status(a):
    st = "STOPPED" if os.path.exists(STOP_FILE) else "ACTIVE"
    return [{"type": "text", "text": f"{st}; log: {LOG_FILE}"}]


def session_stop(a):
    open(STOP_FILE, "w").write("stopped by tool\n")
    log("stop", source="tool")
    return [{"type": "text", "text": "stopped"}]


def session_resume(a):
    global expected_pos
    if os.path.exists(STOP_FILE):
        os.remove(STOP_FILE)
    expected_pos = None
    log("resume")
    return [{"type": "text", "text": "resumed"}]


XY = {"x": {"type": "number", "minimum": 0, "maximum": 1}, "y": {"type": "number", "minimum": 0, "maximum": 1}}
DESTR = {"destructive": {"type": "boolean", "description": "Set true for irreversible actions (delete, send, submit, pay, close unsaved work). Asks the user first."},
         "reason": {"type": "string", "description": "Why this is destructive, shown in the dialog."}}
TOOLS = {
    "screenshot": (screenshot, "Capture the screen (PNG).", {"max_width": {"type": "integer"}}, []),
    "mouse_move": (mouse_move, "Move the pointer to normalized coordinates.", XY, ["x", "y"]),
    "click": (click, "Click at normalized coordinates. Mark destructive clicks.", {**XY, "button": {"enum": ["left", "right", "middle"]}, "count": {"type": "integer"}, **DESTR}, ["x", "y"]),
    "type_text": (type_text, "Type literal text into the focused window. Risky text/newlines ask the user first.", {"text": {"type": "string"}, **DESTR}, ["text"]),
    "press_key": (press_key, "Press a key chord, e.g. [\"ctrl\",\"l\"] or [\"Return\"]. Risky chords ask the user first.", {"chord": {"type": "array", "items": {"type": "string"}}, **DESTR}, ["chord"]),
    "scroll": (scroll, "Scroll (positive delta = down) optionally at coordinates.", {**XY, "delta": {"type": "integer"}}, ["delta"]),
    "list_windows": (list_windows, "List open windows (address, class, title, workspace, geometry).", {}, []),
    "focus_window": (focus_window, "Focus a window by class/title substring or address.", {"window": {"type": "string"}}, ["window"]),
    "click_window": (click_window, "Focus a window and click at 0..1 coordinates inside it. Mark destructive clicks.", {"window": {"type": "string"}, **XY, "button": {"enum": ["left", "right", "middle"]}, "count": {"type": "integer"}, **DESTR}, ["window", "x", "y"]),
    "screenshot_window": (screenshot_window, "Capture only one window (PNG, default max width 1000).", {"window": {"type": "string"}, "max_width": {"type": "integer"}}, ["window"]),
    "session_status": (session_status, "Report whether automation is active or stopped.", {}, []),
    "session_stop": (session_stop, "Stop all actions until the user resumes.", {}, []),
    "session_resume": (session_resume, "Resume after a stop or pause. Only after the user agrees.", {}, []),
}


def reply(i, result=None, error=None):
    msg = {"jsonrpc": "2.0", "id": i}
    msg["error" if error else "result"] = error or result
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


for line in sys.stdin if __name__ == "__main__" else ():
    try:
        req = json.loads(line)
    except ValueError:
        continue
    m, i = req.get("method"), req.get("id")
    if m == "initialize":
        reply(i, {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "wayland-control", "version": "0.5"}})
    elif m == "tools/list":
        reply(i, {"tools": [{"name": n, "description": d, "inputSchema": {"type": "object", "properties": p, "required": r}} for n, (_, d, p, r) in TOOLS.items()]})
    elif m == "tools/call":
        p = req["params"]
        try:
            reply(i, {"content": TOOLS[p["name"]][0](p.get("arguments") or {})})
        except Refused as e:
            reply(i, {"content": [{"type": "text", "text": str(e)}], "isError": True})
        except Exception as e:
            reply(i, {"content": [{"type": "text", "text": f"error: {e}"}], "isError": True})
    elif i is not None:
        reply(i, error={"code": -32601, "message": "unknown method"})
