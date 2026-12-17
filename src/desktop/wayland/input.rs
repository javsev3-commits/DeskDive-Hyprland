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
//! * Text: `wtype`, which speaks the compositor's virtual-keyboard protocol and
//!   so types any Unicode regardless of the active layout.
//! * Takeover: the cursor is polled; movement the injector did not cause is
//!   reported as `Physical` motion. Physical keys and buttons cannot be seen
//!   without reading `/dev/input`, which is deliberately not done here.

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
            (rc >= 0)
                .then_some(())
                .ok_or_else(|| DesktopError::Backend(format!("uinput ioctl: {}", std::io::Error::last_os_error())))
        };
        ioctl(UI_SET_EVBIT, EV_KEY.into())?;
        ioctl(UI_SET_EVBIT, EV_REL.into())?;
        ioctl(UI_SET_EVBIT, EV_SYN.into())?;
        ioctl(UI_SET_RELBIT, REL_WHEEL.into())?;
        for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
            ioctl(UI_SET_KEYBIT, code.into())?;
        }
        for code in 1..=248u16 {
            ioctl(UI_SET_KEYBIT, code.into())?;
        }
        let mut name = [0u8; 80];
        name[..13].copy_from_slice(b"deskdive-virt");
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
        Ok(Self { file })
    }

    fn emit(&mut self, events: &[(u16, u16, i32)]) -> Result<(), DesktopError> {
        let mut bytes = Vec::with_capacity((events.len() + 1) * std::mem::size_of::<RawEvent>());
        for &(kind, code, value) in events.iter().chain(&[(EV_SYN, 0, 0)]) {
            let event = RawEvent { sec: 0, usec: 0, kind, code, value };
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

/// evdev code for a key name, on a US layout. Only used for chords and
/// single keys; text goes through `wtype` and is layout independent.
fn keycode(name: &str) -> Option<u16> {
    let lower = name.to_ascii_lowercase();
    Some(match lower.as_str() {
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
        "pageup" => 104,
        "left" | "arrowleft" => 105,
        "right" | "arrowright" => 106,
        "end" => 107,
        "down" | "arrowdown" => 108,
        "pagedown" => 109,
        "insert" => 110,
        s if s.len() == 1 => {
            let c = s.as_bytes()[0];
            const ROW1: &[u8] = b"qwertyuiop";
            const ROW2: &[u8] = b"asdfghjkl";
            const ROW3: &[u8] = b"zxcvbnm";
            match c {
                b'1'..=b'9' => 2 + u16::from(c - b'1'),
                b'0' => 11,
                b'-' => 12,
                b'=' => 13,
                b'[' => 26,
                b']' => 27,
                b';' => 39,
                b'\'' => 40,
                b'`' => 41,
                b'\\' => 43,
                b',' => 51,
                b'.' => 52,
                b'/' => 53,
                _ => {
                    if let Some(i) = ROW1.iter().position(|&k| k == c) {
                        16 + i as u16
                    } else if let Some(i) = ROW2.iter().position(|&k| k == c) {
                        30 + i as u16
                    } else {
                        44 + ROW3.iter().position(|&k| k == c)? as u16
                    }
                }
            }
        }
        s if s.starts_with('f') => match s[1..].parse::<u16>().ok()? {
            n @ 1..=10 => 58 + n,
            11 => 87,
            12 => 88,
            _ => return None,
        },
        _ => return None,
    })
}

#[derive(Deserialize)]
struct Cursor {
    x: f64,
    y: f64,
}

pub(super) struct Injector {
    hyprland: hyprland::Hyprland,
    device: Mutex<Uinput>,
    /// Logical cursor position the injector last left the pointer at.
    expected: Mutex<Option<(f64, f64)>>,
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
                expected: Mutex::new(None),
                held: Mutex::new((false, false)),
            }),
            Err(error) => {
                tracing::warn!("Hyprland input disabled: {error}");
                None
            }
        }
    }

    fn cursor(&self) -> Result<(f64, f64), DesktopError> {
        let raw = self.hyprland.send("j/cursorpos")?;
        let cursor: Cursor = serde_json::from_slice(&raw)
            .map_err(|e| DesktopError::Backend(format!("Hyprland cursorpos: {e}")))?;
        Ok((cursor.x, cursor.y))
    }

    /// Capture pixels to the compositor's logical layout.
    fn to_logical(monitors: &[WaylandMonitor], x: i32, y: i32) -> Result<(f64, f64), DesktopError> {
        let m = monitors
            .iter()
            .find(|m| {
                let b = m.info.bounds;
                x >= b.x && y >= b.y && x < b.x + b.width as i32 && y < b.y + b.height as i32
            })
            .ok_or_else(|| DesktopError::InvalidInput(format!("point ({x}, {y}) is off every monitor")))?;
        let (b, l) = (m.info.bounds, m.logical);
        Ok((
            f64::from(l.x) + f64::from(x - b.x) * f64::from(l.width) / f64::from(b.width),
            f64::from(l.y) + f64::from(y - b.y) * f64::from(l.height) / f64::from(b.height),
        ))
    }

    fn to_capture(monitors: &[WaylandMonitor], x: f64, y: f64) -> Option<(i32, i32)> {
        let m = monitors.iter().find(|m| {
            let l = m.logical;
            x >= f64::from(l.x) && y >= f64::from(l.y) && x < f64::from(l.x) + f64::from(l.width) && y < f64::from(l.y) + f64::from(l.height)
        })?;
        let (b, l) = (m.info.bounds, m.logical);
        Some((
            b.x + ((x - f64::from(l.x)) * f64::from(b.width) / f64::from(l.width)).round() as i32,
            b.y + ((y - f64::from(l.y)) * f64::from(b.height) / f64::from(l.height)).round() as i32,
        ))
    }

    pub(super) fn pointer(&self, monitors: &[WaylandMonitor]) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let (x, y) = self.cursor()?;
        let (left, right) = *self.held.lock().unwrap();
        Ok(Self::to_capture(monitors, x, y).map(|(x, y)| (x, y, left, right)))
    }

    pub(super) fn move_to(&self, monitors: &[WaylandMonitor], x: i32, y: i32) -> Result<(), DesktopError> {
        let (lx, ly) = Self::to_logical(monitors, x, y)?;
        let (px, py) = (lx.round() as i32, ly.round() as i32);
        // Mark the destination first so the takeover poll never sees our own move.
        *self.expected.lock().unwrap() = Some((f64::from(px), f64::from(py)));
        let modern = self
            .hyprland
            .send(&format!("dispatch hl.dsp.cursor.move({{ x = {px}, y = {py} }})"))?;
        if String::from_utf8_lossy(&modern).trim() != "ok" {
            let legacy = self.hyprland.send(&format!("dispatch movecursor {px} {py}"))?;
            if String::from_utf8_lossy(&legacy).trim() != "ok" {
                return Err(DesktopError::Backend(format!(
                    "Hyprland refused the cursor move: {}",
                    String::from_utf8_lossy(&legacy).trim()
                )));
            }
        }
        Ok(())
    }

    pub(super) fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        let code = match button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Right => BTN_RIGHT,
            MouseButton::Middle => BTN_MIDDLE,
        };
        {
            let mut held = self.held.lock().unwrap();
            match button {
                MouseButton::Left => held.0 = pressed,
                MouseButton::Right => held.1 = pressed,
                MouseButton::Middle => {}
            }
        }
        self.device.lock().unwrap().emit(&[(EV_KEY, code, i32::from(pressed))])
    }

    pub(super) fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        self.device.lock().unwrap().emit(&[(EV_REL, REL_WHEEL, delta.signum())])
    }

    pub(super) fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        let code = keycode(key)
            .ok_or_else(|| DesktopError::InvalidInput(format!("unknown key {key:?}")))?;
        self.device.lock().unwrap().emit(&[(EV_KEY, code, i32::from(pressed))])
    }

    pub(super) async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        // wtype decodes its argv with the C locale's multibyte rules, so a host
        // that scrubbed the environment would reject every non-ASCII character.
        let output = tokio::process::Command::new("wtype")
            .arg("--")
            .arg(text)
            .env("LC_ALL", "C.UTF-8")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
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

    /// Cursor motion the injector did not cause, as a stream of physical events.
    pub(super) fn takeover_events(
        self: std::sync::Arc<Self>,
    ) -> futures::stream::BoxStream<'static, Result<InputEvent, DesktopError>> {
        use futures::StreamExt;
        futures::stream::unfold((self, None::<(f64, f64)>), |(this, mut last)| async move {
            loop {
                tokio::time::sleep(POLL_EVERY).await;
                let Ok(now) = this.cursor() else { continue };
                let expected = *this.expected.lock().unwrap();
                let reference = last.or(expected);
                last = Some(now);
                let Some(was) = reference else { continue };
                let (dx, dy) = (now.0 - was.0, now.1 - was.1);
                if dx.abs().max(dy.abs()) <= TAKEOVER_DEADBAND {
                    continue;
                }
                // Our own moves land on `expected`; anything else is a person.
                if let Some(target) = expected
                    && (now.0 - target.0).abs().max((now.1 - target.1).abs()) <= TAKEOVER_DEADBAND
                {
                    continue;
                }
                *this.expected.lock().unwrap() = Some(now);
                let event = InputEvent {
                    source: InputSource::Physical,
                    at: tokio::time::Instant::now(),
                    kind: InputKind::Motion { dx, dy },
                };
                return Some((Ok(event), (this, last)));
            }
        })
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(bounds: (i32, i32, u32, u32), logical: (i32, i32, u32, u32)) -> WaylandMonitor {
        let rect = |(x, y, width, height)| Rect { x, y, width, height };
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
        assert_eq!(Injector::to_logical(&monitors, 3840 + 100, 50).unwrap(), (2020.0, 50.0));
    }

    #[test]
    fn key_names_map_to_evdev_codes() {
        assert_eq!(keycode("ctrl"), Some(29));
        assert_eq!(keycode("Escape"), Some(1));
        assert_eq!(keycode("a"), Some(30));
        assert_eq!(keycode("q"), Some(16));
        assert_eq!(keycode("z"), Some(44));
        assert_eq!(keycode("1"), Some(2));
        assert_eq!(keycode("F1"), Some(59));
        assert_eq!(keycode("F12"), Some(88));
        assert_eq!(keycode("Return"), Some(28));
        assert_eq!(keycode("nonsense"), None);
    }
}
