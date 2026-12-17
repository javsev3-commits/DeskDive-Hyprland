//! Hyprland pointer and keyboard injection for the grim-based Wayland path.
//!
//! Disabled unless `DESKDIVE_WAYLAND_INPUT=1`, because native Wayland has no
//! in-process confirmation surface of its own: the Hyprland HUD
//! (`overlay::hyprland`) provides Confirm and Stop, and pointer takeover is
//! detected by polling the compositor's cursor position.
//!
//! Mechanics
//! * Pointer position: Hyprland's own request socket (`dispatch
//!   hl.dsp.cursor.move`, with the legacy `movecursor` spelling as fallback).
//! * Buttons, wheel and chords: one virtual `uinput` device. Needs write
//!   access to `/dev/uinput` (a udev ACL or the `input` group).
//!   Key codes assume a US layout, so the virtual keyboard (and only it) is
//!   given one at runtime; the user's own keyboards keep theirs.
//! * Text: `wtype`, which speaks the compositor's virtual-keyboard protocol and
//!   so types any Unicode regardless of the active layout. Text goes out in
//!   short runs, so a stop or a change of focus ends it.
//! * Takeover: the cursor is polled; movement the injector did not cause is
//!   reported as `Physical` motion. Physical keys and buttons cannot be seen
//!   without reading `/dev/input`, which is deliberately not done here.
//! * Nothing is pressed or typed while a confirmation dialog is open: only the
//!   person may answer it, whichever tool asked.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;

use super::*;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_WHEEL: u16 = 0x08;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;

const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;

/// Logical pixels of cursor drift that count as a person moving the mouse.
const TAKEOVER_DEADBAND: f64 = 6.0;
const POLL_EVERY: Duration = Duration::from_millis(25);
/// Polls without any movement after which small leftover drift is forgotten.
const STILL_POLLS: u32 = 40;
/// Characters per `wtype` run, about a tenth of a second of typing. A stop, a
/// takeover or a change of focus takes effect between runs. A run itself is
/// never killed: ending it between a press and its release leaves that key down
/// for good, and the focused window goes on repeating it.
const TEXT_CHUNK: usize = 20;
/// Windows that ask the person for permission, here and in companion tools.
const CONFIRM_TITLES: [&str; 2] = [
    "DeskDive: confirm action",
    "wayland-control: confirm action",
];

#[repr(C)]
struct UinputSetup {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct RawEvent {
    sec: libc::time_t,
    usec: libc::suseconds_t,
    kind: u16,
    code: u16,
    value: i32,
}

struct Uinput {
    file: File,
    /// Unique per process, so this device can be told apart in Hyprland.
    name: String,
}

impl Uinput {
    fn create() -> Result<Self, DesktopError> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")
            .map_err(|e| {
                DesktopError::Unavailable(format!(
                    "cannot open /dev/uinput ({e}); grant your user write access to it"
                ))
            })?;
        let fd = file.as_raw_fd();
        let ioctl = |request: libc::c_ulong, value: libc::c_int| -> Result<(), DesktopError> {
            // SAFETY: fd is an open uinput descriptor and every request takes an int.
            let rc = unsafe { libc::ioctl(fd, request, value) };
            (rc >= 0).then_some(()).ok_or_else(|| {
                DesktopError::Backend(format!("uinput ioctl: {}", std::io::Error::last_os_error()))
            })
        };
        ioctl(UI_SET_EVBIT, EV_KEY.into())?;
        ioctl(UI_SET_EVBIT, EV_REL.into())?;
        ioctl(UI_SET_EVBIT, EV_SYN.into())?;
        for axis in [REL_X, REL_Y, REL_WHEEL] {
            ioctl(UI_SET_RELBIT, axis.into())?;
        }
        for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
            ioctl(UI_SET_KEYBIT, code.into())?;
        }
        for code in 1..=248u16 {
            ioctl(UI_SET_KEYBIT, code.into())?;
        }
        let label = format!("deskdive-virt-{}", std::process::id());
        let mut name = [0u8; 80];
        name[..label.len()].copy_from_slice(label.as_bytes());
        let setup = UinputSetup {
            bustype: 0x03,
            vendor: 0xd35d,
            product: 0x0001,
            version: 1,
            name,
            ff_effects_max: 0,
        };
        // SAFETY: setup is a live, correctly laid out uinput_setup.
        let rc = unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) };
        if rc < 0 {
            return Err(DesktopError::Backend(format!(
                "uinput setup: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: no argument.
        if unsafe { libc::ioctl(fd, UI_DEV_CREATE) } < 0 {
            return Err(DesktopError::Backend(format!(
                "uinput create: {}",
                std::io::Error::last_os_error()
            )));
        }
        // The compositor discovers the new device asynchronously.
        std::thread::sleep(Duration::from_millis(300));
        Ok(Self { file, name: label })
    }

    fn emit(&mut self, events: &[(u16, u16, i32)]) -> Result<(), DesktopError> {
        let mut bytes = Vec::with_capacity((events.len() + 1) * std::mem::size_of::<RawEvent>());
        for &(kind, code, value) in events.iter().chain(&[(EV_SYN, 0, 0)]) {
            let event = RawEvent {
                sec: 0,
                usec: 0,
                kind,
                code,
                value,
            };
            // SAFETY: RawEvent is plain old data with no padding-dependent invariants.
            bytes.extend_from_slice(unsafe {
                std::slice::from_raw_parts(
                    (&event as *const RawEvent).cast::<u8>(),
                    std::mem::size_of::<RawEvent>(),
                )
            });
        }
        self.file
            .write_all(&bytes)
            .map_err(|e| DesktopError::Backend(format!("uinput write: {e}")))
    }
}

impl Drop for Uinput {
    fn drop(&mut self) {
        // SAFETY: no argument; the descriptor is still open.
        unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY) };
    }
}

/// evdev code for a key name on a US layout, and whether Shift produces it.
/// Only used for chords and single keys; text goes through `wtype`.
fn stroke(name: &str) -> Option<(u16, bool)> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return char_stroke(c);
    }
    let lower = name.to_ascii_lowercase();
    let code = match lower.as_str() {
        "ctrl" | "control" => 29,
        "shift" => 42,
        "alt" => 56,
        "super" | "win" | "meta" | "cmd" => 125,
        "esc" | "escape" => 1,
        "enter" | "return" => 28,
        "backspace" => 14,
        "delete" | "del" => 111,
        "tab" => 15,
        "space" => 57,
        "home" => 102,
        "up" | "arrowup" => 103,
        "pageup" | "page_up" => 104,
        "left" | "arrowleft" => 105,
        "right" | "arrowright" => 106,
        "end" => 107,
        "down" | "arrowdown" => 108,
        "pagedown" | "page_down" => 109,
        "insert" => 110,
        "capslock" => 58,
        "menu" | "contextmenu" => 127,
        "print" | "printscreen" => 99,
        "pause" => 119,
        "plus" => return char_stroke('+'),
        "minus" => return char_stroke('-'),
        "comma" => return char_stroke(','),
        "period" => return char_stroke('.'),
        "slash" => return char_stroke('/'),
        s => match s.strip_prefix('f')?.parse::<u16>().ok()? {
            n @ 1..=10 => 58 + n,
            n @ 11..=12 => 76 + n,
            n @ 13..=24 => 170 + n,
            _ => return None,
        },
    };
    Some((code, false))
}

fn char_stroke(c: char) -> Option<(u16, bool)> {
    /// (first evdev code, unshifted, shifted) for each run of adjacent keys.
    const ROWS: [(u16, &str, &str); 6] = [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
        (57, " ", ""),
        (15, "\t", ""),
    ];
    ROWS.iter().find_map(|&(first, plain, shifted)| {
        let at = |row: &str| row.chars().position(|k| k == c).map(|i| first + i as u16);
        at(plain)
            .map(|code| (code, false))
            .or_else(|| at(shifted).map(|code| (code, true)))
    })
}

const SHIFT: u16 = 42;

/// Keys this device is holding, and the Shift it added for a shifted symbol.
#[derive(Default)]
struct Keys {
    down: Vec<u16>,
    implied_shift: Option<u16>,
}

impl Keys {
    /// The key events for one press or release, in order.
    ///
    /// "?" needs Shift whatever else is held. "A" alone means a capital, but in
    /// a chord such as ctrl+A it only names the key, as it does in every menu.
    fn events(&mut self, code: u16, shifted: bool, pressed: bool) -> Vec<(u16, i32)> {
        let letter = matches!(code, 16..=25 | 30..=38 | 44..=50);
        if pressed {
            let add = shifted && !self.down.contains(&SHIFT) && !(letter && !self.down.is_empty());
            self.down.push(code);
            if add {
                self.implied_shift = Some(code);
                return vec![(SHIFT, 1), (code, 1)];
            }
            return vec![(code, 1)];
        }
        self.down.retain(|&held| held != code);
        if self.implied_shift == Some(code) {
            self.implied_shift = None;
            return vec![(code, 0), (SHIFT, 0)];
        }
        vec![(code, 0)]
    }
}

/// Where the pointer should be, and how far something else has pushed it.
///
/// Every read goes through `drift`, so slow movement adds up instead of staying
/// below the deadband one poll at a time. The lock around it also covers the
/// injector's own moves, so a poll never sees one half done.
#[derive(Default)]
struct Track {
    expected: Option<(f64, f64)>,
    pushed: (f64, f64),
    still: u32,
}

impl Track {
    fn drift(&mut self, now: (f64, f64)) {
        let was = self.expected.replace(now).unwrap_or(now);
        if now == was {
            self.still += 1;
            if self.still >= STILL_POLLS {
                self.pushed = (0.0, 0.0);
            }
        } else {
            self.still = 0;
            self.pushed.0 += now.0 - was.0;
            self.pushed.1 += now.1 - was.1;
        }
    }

    /// Movement past the deadband, reported once.
    fn takeover(&mut self) -> Option<(f64, f64)> {
        let (dx, dy) = self.pushed;
        (dx.hypot(dy) > TAKEOVER_DEADBAND).then(|| {
            self.pushed = (0.0, 0.0);
            (dx, dy)
        })
    }
}

/// One cursor per compositor, so one record per process. `focus_window` runs
/// outside the injector and may warp the cursor too.
static TRACK: Mutex<Track> = Mutex::new(Track {
    expected: None,
    pushed: (0.0, 0.0),
    still: 0,
});

fn cursor(hyprland: &hyprland::Hyprland) -> Result<(f64, f64), DesktopError> {
    let raw = hyprland.send("j/cursorpos")?;
    let cursor: Cursor = serde_json::from_slice(&raw)
        .map_err(|e| DesktopError::Backend(format!("Hyprland cursorpos: {e}")))?;
    Ok((cursor.x, cursor.y))
}

/// Which way to step off logical column `px` without leaving its monitor.
fn nudge(monitors: &[WaylandMonitor], px: i32) -> i32 {
    let at_left_edge = monitors
        .iter()
        .any(|m| (m.logical.x..m.logical.x + 4).contains(&px));
    if at_left_edge { 1 } else { -1 }
}

#[derive(Debug, Deserialize)]
struct Client {
    address: String,
    #[serde(default)]
    mapped: bool,
    #[serde(default)]
    class: String,
    #[serde(default)]
    title: String,
}

fn clients(hyprland: &hyprland::Hyprland) -> Result<Vec<Client>, DesktopError> {
    let mut all: Vec<Client> = serde_json::from_slice(&hyprland.send("j/clients")?)
        .map_err(|e| DesktopError::Backend(format!("Hyprland clients: {e}")))?;
    all.retain(|c| c.mapped);
    Ok(all)
}

fn awaiting_person(clients: &[Client]) -> bool {
    clients
        .iter()
        .any(|c| CONFIRM_TITLES.contains(&c.title.as_str()))
}

/// Whether a confirmation dialog's process is running, under `proc`. Its window
/// only appears some 0.2 seconds after its process.
fn dialog_starting(proc: &std::path::Path) -> bool {
    let asks = |cmdline: Vec<u8>| {
        cmdline.split(|b| *b == 0).any(|arg| {
            arg.strip_prefix(b"--title=")
                .is_some_and(|title| CONFIRM_TITLES.iter().any(|t| t.as_bytes() == title))
        })
    };
    std::fs::read_dir(proc).is_ok_and(|entries| {
        entries
            .flatten()
            .filter_map(|entry| std::fs::read(entry.path().join("cmdline")).ok())
            .any(asks)
    })
}

/// The one window `target` names: its address, exact title or class, or else a
/// part of the title or class. Several equally good matches are an error, since
/// picking one would send the next keystrokes to a window nobody chose.
fn pick<'a>(clients: &'a [Client], target: &str) -> Result<&'a Client, DesktopError> {
    let want = target.trim().to_lowercase();
    let tiers: [&dyn Fn(&Client) -> bool; 3] = [
        &|c| c.address.to_lowercase() == want,
        &|c| c.title.to_lowercase() == want || c.class.to_lowercase() == want,
        &|c| c.title.to_lowercase().contains(&want) || c.class.to_lowercase().contains(&want),
    ];
    for tier in tiers {
        let hits: Vec<_> = clients.iter().filter(|c| tier(c)).collect();
        match hits[..] {
            [] => continue,
            [one] => return Ok(one),
            _ => {
                return Err(DesktopError::InvalidInput(format!(
                    "{} windows match {target:?}; use the window id",
                    hits.len()
                )));
            }
        }
    }
    Err(DesktopError::InvalidInput(format!(
        "no window matches {target:?}"
    )))
}

fn dispatch(hyprland: &hyprland::Hyprland, lua: &str, legacy: &str) -> Result<(), DesktopError> {
    let modern = hyprland.send(&format!("dispatch {lua}"))?;
    if String::from_utf8_lossy(&modern).trim() == "ok" {
        return Ok(());
    }
    let reply = hyprland.send(&format!("dispatch {legacy}"))?;
    match String::from_utf8_lossy(&reply).trim() {
        "ok" => Ok(()),
        refused => Err(DesktopError::Backend(format!(
            "Hyprland refused {legacy}: {refused}"
        ))),
    }
}

/// Focus a window through Hyprland, switching to its workspace. `None` outside
/// a Hyprland session, where the caller has other ways to do it.
pub(super) fn focus_window(target: &str) -> Option<Result<(), DesktopError>> {
    let hyprland = hyprland::Hyprland::from_env()?;
    Some(focus_on(&hyprland, target))
}

fn focus_on(hyprland: &hyprland::Hyprland, target: &str) -> Result<(), DesktopError> {
    let all = clients(hyprland)?;
    let address = &pick(&all, target)?.address;
    // Hyprland may warp the cursor to the window. That is not a person.
    let mut track = TRACK.lock().unwrap();
    track.drift(cursor(hyprland)?);
    dispatch(
        hyprland,
        &format!("hl.dsp.focus({{ window = \"address:{address}\" }})"),
        &format!("focuswindow address:{address}"),
    )?;
    track.expected = Some(cursor(hyprland)?);
    Ok(())
}

#[derive(Deserialize)]
struct Cursor {
    x: f64,
    y: f64,
}

pub(super) struct Injector {
    hyprland: hyprland::Hyprland,
    device: Mutex<Uinput>,
    keys: Mutex<Keys>,
    held: Mutex<(bool, bool)>,
}

impl Injector {
    /// `None` unless opted in, in a Hyprland session, with uinput access.
    pub(super) fn open(hyprland: &hyprland::Hyprland) -> Option<Self> {
        if std::env::var("DESKDIVE_WAYLAND_INPUT").as_deref() != Ok("1") {
            return None;
        }
        match Uinput::create() {
            Ok(device) => Some(Self {
                hyprland: hyprland.clone(),
                device: Mutex::new(device),
                keys: Mutex::default(),
                held: Mutex::new((false, false)),
            }),
            Err(error) => {
                tracing::warn!("Hyprland input disabled: {error}");
                None
            }
        }
    }

    /// Refuse to act while a person is being asked for permission.
    fn check_no_dialog(&self) -> Result<(), DesktopError> {
        if dialog_starting(std::path::Path::new("/proc"))
            || awaiting_person(&clients(&self.hyprland)?)
        {
            return Err(DesktopError::Backend(
                "a confirmation dialog is open; only the person may answer it".into(),
            ));
        }
        Ok(())
    }

    fn active_address(&self) -> Option<String> {
        let raw = self.hyprland.send("j/activewindow").ok()?;
        let window: serde_json::Value = serde_json::from_slice(&raw).ok()?;
        window["address"].as_str().map(str::to_owned)
    }

    /// Give the virtual keyboard the US layout its key codes assume. Checked
    /// before each chord because a config reload resets it. The change is not
    /// written to any file and goes away with the device.
    fn use_us_layout(&self, device: &str) -> Result<(), DesktopError> {
        let is_us = || -> Result<bool, DesktopError> {
            let raw = self.hyprland.send("j/devices")?;
            let devices: serde_json::Value = serde_json::from_slice(&raw)
                .map_err(|e| DesktopError::Backend(format!("Hyprland devices: {e}")))?;
            Ok(has_plain_us_layout(&devices, device))
        };
        if is_us()? {
            return Ok(());
        }
        let lua = format!(
            "eval hl.device({{ name = \"{device}\", kb_layout = \"us\", kb_variant = \"\", kb_options = \"\" }})"
        );
        if String::from_utf8_lossy(&self.hyprland.send(&lua)?).trim() != "ok" {
            // Configs written before Hyprland's Lua provider.
            for (option, value) in [("kb_variant", ""), ("kb_options", ""), ("kb_layout", "us")] {
                self.hyprland
                    .send(&format!("keyword device[{device}]:{option} {value}"))?;
            }
        }
        is_us()?.then_some(()).ok_or_else(|| {
            DesktopError::Backend("Hyprland did not give the virtual keyboard a US layout".into())
        })
    }

    /// Capture pixels to the compositor's logical layout.
    fn to_logical(monitors: &[WaylandMonitor], x: i32, y: i32) -> Result<(f64, f64), DesktopError> {
        let m = monitors
            .iter()
            .find(|m| {
                let b = m.info.bounds;
                x >= b.x && y >= b.y && x < b.x + b.width as i32 && y < b.y + b.height as i32
            })
            .ok_or_else(|| {
                DesktopError::InvalidInput(format!("point ({x}, {y}) is off every monitor"))
            })?;
        let (b, l) = (m.info.bounds, m.logical);
        Ok((
            f64::from(l.x) + f64::from(x - b.x) * f64::from(l.width) / f64::from(b.width),
            f64::from(l.y) + f64::from(y - b.y) * f64::from(l.height) / f64::from(b.height),
        ))
    }

    fn to_capture(monitors: &[WaylandMonitor], x: f64, y: f64) -> Option<(i32, i32)> {
        let m = monitors.iter().find(|m| {
            let l = m.logical;
            x >= f64::from(l.x)
                && y >= f64::from(l.y)
                && x < f64::from(l.x) + f64::from(l.width)
                && y < f64::from(l.y) + f64::from(l.height)
        })?;
        let (b, l) = (m.info.bounds, m.logical);
        Some((
            b.x + ((x - f64::from(l.x)) * f64::from(b.width) / f64::from(l.width)).round() as i32,
            b.y + ((y - f64::from(l.y)) * f64::from(b.height) / f64::from(l.height)).round() as i32,
        ))
    }

    pub(super) fn pointer(
        &self,
        monitors: &[WaylandMonitor],
    ) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let (x, y) = cursor(&self.hyprland)?;
        let (left, right) = *self.held.lock().unwrap();
        Ok(Self::to_capture(monitors, x, y).map(|(x, y)| (x, y, left, right)))
    }

    pub(super) fn move_to(
        &self,
        monitors: &[WaylandMonitor],
        x: i32,
        y: i32,
    ) -> Result<(), DesktopError> {
        let (lx, ly) = Self::to_logical(monitors, x, y)?;
        // Round down: the last pixel of a scaled monitor would otherwise round
        // up to a coordinate on the next monitor, or on none.
        let (px, py) = (lx.floor() as i32, ly.floor() as i32);
        let mut track = TRACK.lock().unwrap();
        // Keep what a person did since the last look; this move would hide it.
        track.drift(cursor(&self.hyprland)?);
        dispatch(
            &self.hyprland,
            &format!("hl.dsp.cursor.move({{ x = {px}.5, y = {py}.5 }})"),
            &format!("movecursor {px} {py}"),
        )?;
        track.expected = Some((f64::from(px), f64::from(py)));
        // Hyprland does not end the pointer event of a warp, so the window
        // would not react to it yet and GTK would drop a wheel step that
        // follows. Real motion ends it: one pixel and back, from the middle of
        // the pixel so that rounding cannot leave the cursor on another one.
        let step = nudge(monitors, px);
        self.device.lock().unwrap().emit(&[
            (EV_REL, REL_X, step),
            (EV_SYN, 0, 0),
            (EV_REL, REL_X, -step),
        ])
    }

    pub(super) fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        let code = match button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Right => BTN_RIGHT,
            MouseButton::Middle => BTN_MIDDLE,
        };
        if pressed {
            self.check_no_dialog()?;
        }
        {
            let mut held = self.held.lock().unwrap();
            match button {
                MouseButton::Left => held.0 = pressed,
                MouseButton::Right => held.1 = pressed,
                MouseButton::Middle => {}
            }
        }
        self.device
            .lock()
            .unwrap()
            .emit(&[(EV_KEY, code, i32::from(pressed))])
    }

    pub(super) fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        self.check_no_dialog()?;
        self.device
            .lock()
            .unwrap()
            .emit(&[(EV_REL, REL_WHEEL, delta.signum())])
    }

    pub(super) fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        let (code, shifted) = stroke(key).ok_or_else(|| {
            DesktopError::InvalidInput(match key.chars().count() {
                1 => format!("{key:?} is not on a US keyboard; use text to type it"),
                _ => format!("unknown key {key:?}"),
            })
        })?;
        let mut device = self.device.lock().unwrap();
        let mut keys = self.keys.lock().unwrap();
        if pressed && keys.down.is_empty() {
            self.check_no_dialog()?;
            self.use_us_layout(&device.name)?;
        }
        for (code, value) in keys.events(code, shifted, pressed) {
            device.emit(&[(EV_KEY, code, value)])?;
        }
        Ok(())
    }

    pub(super) async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        let chars: Vec<char> = text.chars().collect();
        let mut target = None;
        for (i, chunk) in chars.chunks(TEXT_CHUNK).enumerate() {
            self.check_no_dialog()?;
            let focused = self.active_address();
            if i > 0 && focused != target {
                return Err(DesktopError::Backend(format!(
                    "the focused window changed, so typing stopped after {} of {} characters",
                    i * TEXT_CHUNK,
                    chars.len()
                )));
            }
            target = focused;
            wtype(&chunk.iter().collect::<String>()).await?;
        }
        Ok(())
    }

    /// Cursor motion the injector did not cause, as a stream of physical events.
    pub(super) fn takeover_events(
        self: std::sync::Arc<Self>,
    ) -> futures::stream::BoxStream<'static, Result<InputEvent, DesktopError>> {
        use futures::StreamExt;
        futures::stream::unfold(self, |this| async move {
            loop {
                tokio::time::sleep(POLL_EVERY).await;
                let moved = {
                    let mut track = TRACK.lock().unwrap();
                    let Ok(now) = cursor(&this.hyprland) else {
                        continue;
                    };
                    track.drift(now);
                    track.takeover()
                };
                if let Some((dx, dy)) = moved {
                    let event = InputEvent {
                        source: InputSource::Physical,
                        at: tokio::time::Instant::now(),
                        kind: InputKind::Motion { dx, dy },
                    };
                    return Some((Ok(event), this));
                }
            }
        })
        .boxed()
    }
}

fn has_plain_us_layout(devices: &serde_json::Value, name: &str) -> bool {
    devices["keyboards"].as_array().is_some_and(|all| {
        all.iter().any(|k| {
            k["name"] == name && k["layout"] == "us" && k["variant"] == "" && k["options"] == ""
        })
    })
}

async fn wtype(text: &str) -> Result<(), DesktopError> {
    // wtype decodes its argv with the C locale's multibyte rules, so a host
    // that scrubbed the environment would reject every non-ASCII character.
    let output = tokio::process::Command::new("wtype")
        .arg("--")
        .arg(text)
        .env("LC_ALL", "C.UTF-8")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // Dropped on a stop, this still lets the short run finish. See TEXT_CHUNK.
        .output()
        .await
        .map_err(|e| DesktopError::Unavailable(format!("wtype is required for typing: {e}")))?;
    output.status.success().then_some(()).ok_or_else(|| {
        DesktopError::Backend(format!(
            "wtype failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(bounds: (i32, i32, u32, u32), logical: (i32, i32, u32, u32)) -> WaylandMonitor {
        let rect = |(x, y, width, height)| Rect {
            x,
            y,
            width,
            height,
        };
        WaylandMonitor {
            info: MonitorInfo {
                id: "M".into(),
                bounds: rect(bounds),
                scale_factor: 2.0,
                primary: true,
            },
            logical: rect(logical),
        }
    }

    #[test]
    fn uinput_structs_match_the_kernel_abi() {
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::size_of::<RawEvent>(), 24);
    }

    #[test]
    fn capture_pixels_map_to_logical_and_back() {
        let monitors = [monitor((0, 0, 3840, 2160), (0, 0, 1920, 1080))];
        let (lx, ly) = Injector::to_logical(&monitors, 960, 540).unwrap();
        assert_eq!((lx, ly), (480.0, 270.0));
        assert_eq!(Injector::to_capture(&monitors, lx, ly), Some((960, 540)));
        assert!(Injector::to_logical(&monitors, 4000, 10).is_err());
    }

    #[test]
    fn second_monitor_is_offset_by_its_layout_position() {
        let monitors = [
            monitor((0, 0, 3840, 2160), (0, 0, 1920, 1080)),
            monitor((3840, 0, 1920, 1080), (1920, 0, 1920, 1080)),
        ];
        assert_eq!(
            Injector::to_logical(&monitors, 3840 + 100, 50).unwrap(),
            (2020.0, 50.0)
        );
    }

    #[test]
    fn the_last_pixel_stays_on_its_own_monitor() {
        let monitors = [
            monitor((0, 0, 3840, 2160), (0, 0, 1920, 1080)),
            monitor((3840, 0, 1920, 1080), (1920, 0, 1920, 1080)),
        ];
        let (x, y) = Injector::to_logical(&monitors, 3839, 2159).unwrap();
        assert_eq!((x.floor(), y.floor()), (1919.0, 1079.0));
    }

    #[test]
    fn the_nudge_after_a_move_stays_on_its_own_monitor() {
        let monitors = [
            monitor((0, 0, 3840, 2160), (0, 0, 1920, 1080)),
            monitor((3840, 0, 1920, 1080), (1920, 0, 1920, 1080)),
        ];
        for (px, step) in [(0, 1), (960, -1), (1919, -1), (1920, 1), (3839, -1)] {
            assert_eq!(nudge(&monitors, px), step, "{px}");
        }
    }

    #[test]
    fn a_dialog_counts_from_the_start_of_its_process() {
        let proc = tempfile::tempdir().unwrap();
        let run = |pid: &str, cmdline: &str| {
            std::fs::create_dir(proc.path().join(pid)).unwrap();
            std::fs::write(proc.path().join(pid).join("cmdline"), cmdline).unwrap();
        };
        run("1", "grep\0DeskDive: confirm action\0");
        run("2", "zenity\0--question\0--title=Something else\0");
        assert!(!dialog_starting(proc.path()));
        run(
            "3",
            "zenity\0--title=wayland-control: confirm action\0--width=420\0",
        );
        assert!(dialog_starting(proc.path()));
    }

    #[test]
    fn key_names_map_to_us_evdev_codes_and_shift() {
        for (name, code, shifted) in [
            ("ctrl", 29, false),
            ("Escape", 1, false),
            ("a", 30, false),
            ("A", 30, true),
            ("q", 16, false),
            ("z", 44, false),
            ("1", 2, false),
            ("0", 11, false),
            ("!", 2, true),
            ("=", 13, false),
            ("+", 13, true),
            ("plus", 13, true),
            ("[", 26, false),
            (";", 39, false),
            ("'", 40, false),
            ("`", 41, false),
            ("~", 41, true),
            ("\\", 43, false),
            ("|", 43, true),
            ("/", 53, false),
            ("?", 53, true),
            (" ", 57, false),
            ("F1", 59, false),
            ("F10", 68, false),
            ("F11", 87, false),
            ("F12", 88, false),
            ("F13", 183, false),
            ("F24", 194, false),
            ("Menu", 127, false),
            ("Return", 28, false),
        ] {
            assert_eq!(stroke(name), Some((code, shifted)), "{name}");
        }
        for name in ["nonsense", "fx", "F0", "F25", "ñ", ""] {
            assert_eq!(stroke(name), None, "{name}");
        }
    }

    #[test]
    fn shift_is_added_for_symbols_and_lone_capitals_only() {
        let mut keys = Keys::default();
        assert_eq!(keys.events(30, true, true), [(42, 1), (30, 1)]);
        assert_eq!(keys.events(30, true, false), [(30, 0), (42, 0)]);
        // ctrl+A is ctrl+a, ctrl+? is ctrl+shift+/.
        assert_eq!(keys.events(29, false, true), [(29, 1)]);
        assert_eq!(keys.events(30, true, true), [(30, 1)]);
        assert_eq!(keys.events(30, true, false), [(30, 0)]);
        assert_eq!(keys.events(53, true, true), [(42, 1), (53, 1)]);
        assert_eq!(keys.events(53, true, false), [(53, 0), (42, 0)]);
        assert_eq!(keys.events(29, false, false), [(29, 0)]);
        // An explicit Shift is not pressed twice or released early.
        assert_eq!(keys.events(42, false, true), [(42, 1)]);
        assert_eq!(keys.events(53, true, true), [(53, 1)]);
        assert_eq!(keys.events(53, true, false), [(53, 0)]);
        assert_eq!(keys.events(42, false, false), [(42, 0)]);
        assert!(keys.down.is_empty() && keys.implied_shift.is_none());
    }

    #[test]
    fn slow_movement_adds_up_to_a_takeover() {
        let mut track = Track::default();
        track.drift((100.0, 100.0));
        assert_eq!(track.takeover(), None);
        for step in 1..=6 {
            track.drift((100.0 + f64::from(step), 100.0));
            assert_eq!(track.takeover(), None, "step {step}");
        }
        track.drift((107.0, 100.0));
        assert_eq!(track.takeover(), Some((7.0, 0.0)));
        assert_eq!(track.takeover(), None);
    }

    #[test]
    fn jitter_and_old_drift_are_not_a_takeover() {
        let mut track = Track::default();
        for i in 0..50 {
            track.drift((100.0 + f64::from(i % 2) * 4.0, 100.0));
            assert_eq!(track.takeover(), None);
        }
        for _ in 0..=STILL_POLLS {
            track.drift((104.0, 100.0));
        }
        assert_eq!(track.pushed, (0.0, 0.0));
    }

    #[test]
    fn a_window_is_picked_only_when_the_name_is_unambiguous() {
        let client = |address: &str, class: &str, title: &str| Client {
            address: address.into(),
            mapped: true,
            class: class.into(),
            title: title.into(),
        };
        let all = [
            client("0x1", "foot", "notes"),
            client("0x2", "foot", "build log"),
            client("0x3", "editor", "Notes on foot"),
        ];
        assert_eq!(pick(&all, "0x2").unwrap().address, "0x2");
        assert_eq!(pick(&all, "Notes").unwrap().address, "0x1");
        assert_eq!(pick(&all, "BUILD").unwrap().address, "0x2");
        assert!(
            pick(&all, "foot")
                .unwrap_err()
                .to_string()
                .contains("2 windows")
        );
        assert!(
            pick(&all, "browser")
                .unwrap_err()
                .to_string()
                .contains("no window")
        );
    }

    #[test]
    fn any_open_confirmation_dialog_blocks_input() {
        let titled = |title: &str| Client {
            address: "0x1".into(),
            mapped: true,
            class: "zenity".into(),
            title: title.into(),
        };
        assert!(awaiting_person(&[
            titled("x"),
            titled("DeskDive: confirm action")
        ]));
        assert!(awaiting_person(&[titled(
            "wayland-control: confirm action"
        )]));
        assert!(!awaiting_person(&[titled("Choose a file")]));
    }

    #[test]
    fn only_this_keyboard_with_a_plain_us_layout_counts() {
        let devices = serde_json::json!({ "keyboards": [
            { "name": "mine", "layout": "latam", "variant": "", "options": "" },
            { "name": "other", "layout": "us", "variant": "", "options": "" },
            { "name": "intl", "layout": "us", "variant": "intl", "options": "" },
        ]});
        assert!(!has_plain_us_layout(&devices, "mine"));
        assert!(has_plain_us_layout(&devices, "other"));
        assert!(!has_plain_us_layout(&devices, "intl"));
        assert!(!has_plain_us_layout(&devices, "absent"));
    }
}
