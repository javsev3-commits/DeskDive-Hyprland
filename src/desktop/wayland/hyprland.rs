//! Hyprland's own answers about monitors and the focused window, for the
//! grim-based Wayland path. Capture itself stays with grim; this module only
//! asks the compositor what the desktop looks like (`j/monitors`,
//! `j/activewindow` on the request socket), hands the facts to the shared
//! `place_monitors`, and maps the focused window into the placed pixels.
//!
//! The socket answers one request per connection, at
//! `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`.

use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use serde::Deserialize;

use super::*;

const TIMEOUT: Duration = Duration::from_secs(2);
/// Replies are a few KiB; anything near this is not Hyprland talking.
const MAX_REPLY: u64 = 1 << 20;

type Grab = fn(&WaylandMonitor) -> Result<RgbaImage, DesktopError>;

pub(super) struct Hyprland {
    socket: PathBuf,
    /// Whether this driver's own snapshot came from Hyprland. Copied by
    /// `Clone`, so one observation cannot flip another's capture mode.
    pub typed: AtomicBool,
    /// Shared only so a degrade is logged once per session, not per clone.
    pub(super) degraded: Arc<AtomicBool>,
    grab: Grab,
}

impl Clone for Hyprland {
    fn clone(&self) -> Self {
        Self {
            socket: self.socket.clone(),
            typed: AtomicBool::new(self.typed.load(Ordering::Relaxed)),
            degraded: Arc::clone(&self.degraded),
            grab: self.grab,
        }
    }
}

impl Hyprland {
    /// `None` outside a Hyprland session, or when its socket is not the
    /// compositor on `WAYLAND_DISPLAY`.
    pub fn from_env() -> Option<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR");
        let display = std::env::var_os("WAYLAND_DISPLAY");
        // MCP hosts and services often start DeskDive with a scrubbed
        // environment that has `WAYLAND_DISPLAY` but no signature.
        let signature = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
            .filter(|value| !value.is_empty())
            .or_else(|| discover_signature(runtime.as_deref()?, display.as_deref()?));
        Self::from_vars(runtime, signature, display)
    }

    fn from_vars(
        runtime: Option<std::ffi::OsString>,
        signature: Option<std::ffi::OsString>,
        wayland_display: Option<std::ffi::OsString>,
    ) -> Option<Self> {
        let dir = PathBuf::from(runtime?).join("hypr").join(signature?);
        let socket = dir.join(".socket.sock");
        if !socket.exists() {
            return None;
        }
        // A nested compositor keeps the parent's signature and sets its own
        // `WAYLAND_DISPLAY`. The lock's second line is the socket Hyprland
        // is serving; typed capture is only for that display.
        lock_matches_display(&dir.join("hyprland.lock"), &wayland_display?)
            .then(|| Self::at(socket, grim_output))
    }

    pub(super) fn at(socket: PathBuf, grab: Grab) -> Self {
        Self {
            socket,
            typed: AtomicBool::new(true),
            degraded: Arc::new(AtomicBool::new(false)),
            grab,
        }
    }

    /// The enabled monitors, placed in capture pixels by the shared placement.
    pub fn monitors(&self) -> Result<Vec<WaylandMonitor>, DesktopError> {
        let raw: Vec<RawMonitor> = parse("monitors", &self.request("j/monitors")?)?;
        place(raw)
    }

    /// The focused window in `monitors`' pixels, or `None` when nothing is focused.
    pub fn active_window(
        &self,
        monitors: &[WaylandMonitor],
    ) -> Result<Option<WindowInfo>, DesktopError> {
        parse_active_window(&self.request("j/activewindow")?, monitors)
    }

    /// Each touched monitor at its own native size, composed like KWin's.
    pub fn capture(
        &self,
        monitors: &[WaylandMonitor],
        bounds: Rect,
    ) -> Result<RgbaImage, DesktopError> {
        let hit = capture_targets(monitors, bounds)?;
        let mut canvas = blank_canvas(bounds)?;
        let grab = self.grab;
        let frames: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = hit
                .iter()
                .map(|&monitor| scope.spawn(move || grab(monitor)))
                .collect();
            workers
                .into_iter()
                .map(|worker| {
                    worker.join().unwrap_or_else(|_| {
                        Err(DesktopError::Backend("capture thread panicked".into()))
                    })
                })
                .collect()
        });
        for (monitor, frame) in hit.into_iter().zip(frames) {
            let frame = frame?;
            let native = (monitor.info.bounds.width, monitor.info.bounds.height);
            if frame.dimensions() != native {
                return Err(DesktopError::Backend(format!(
                    "{} was captured at {}x{}, Hyprland reports {}x{}",
                    monitor.info.id,
                    frame.width(),
                    frame.height(),
                    native.0,
                    native.1
                )));
            }
            copy_monitor(&mut canvas, bounds, &frame, monitor.info.bounds);
        }
        Ok(canvas)
    }

    fn request(&self, command: &str) -> Result<Vec<u8>, DesktopError> {
        request_within(&self.socket, command, TIMEOUT)
    }

    /// One raw request on the socket, for the input injector.
    pub(super) fn send(&self, command: &str) -> Result<Vec<u8>, DesktopError> {
        self.request(command)
    }
}

/// What the driver reports when Hyprland stops answering: one monitor over the
/// area the typed ones covered, the same shape `WaylandDesktop::new` starts with.
pub(super) fn single_monitor(typed: &[WaylandMonitor]) -> WaylandMonitor {
    let bounds = monitor_union(typed).unwrap_or(Rect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    });
    WaylandMonitor {
        info: MonitorInfo {
            id: "wayland".into(),
            bounds,
            scale_factor: 1.0,
            primary: true,
        },
        logical: bounds,
    }
}

/// `grim` arguments selecting one output at its native size.
///
/// grim's image is `logical_size * scale`, and it will not apply a scale
/// below 1 unless `-s` asks. The factor is native/logical, so a 1920×1080
/// output whose layout is 2880×1620 is captured at 1920×1080. The printed
/// two-decimal scale (0.67 for 2/3) is not that factor: `-s 0.67` comes out
/// near 1930×1085 and the size check rejects it.
fn grim_args(monitor: &WaylandMonitor) -> Vec<String> {
    let mut args = vec!["-o".into(), monitor.info.id.clone()];
    if let Some(scale) = grim_scale_arg(monitor) {
        args.extend(["-s".into(), scale]);
    }
    args
}

fn grim_scale_arg(monitor: &WaylandMonitor) -> Option<String> {
    let logical_w = monitor.logical.width;
    let logical_h = monitor.logical.height;
    let native_w = monitor.info.bounds.width;
    let native_h = monitor.info.bounds.height;
    if logical_w == 0 || logical_h == 0 {
        return None;
    }
    let scale = f64::from(native_w) / f64::from(logical_w);
    if !scale.is_finite() || scale >= 1.0 {
        return None;
    }
    Some(format_grim_scale(
        logical_w, logical_h, native_w, native_h, scale,
    ))
}

/// Shortest decimal grim's `strtod` turns back into a factor whose truncated
/// `logical * scale` is the native size on both axes.
fn format_grim_scale(lw: u32, lh: u32, nw: u32, nh: u32, mut scale: f64) -> String {
    let produced = |logical: u32, factor: f64| (f64::from(logical) * factor).trunc() as u32;
    let fits = |factor: f64| produced(lw, factor) == nw && produced(lh, factor) == nh;
    for _ in 0..8 {
        if fits(scale) {
            break;
        }
        scale = scale.next_up();
    }
    for digits in 1..=17 {
        let text = format!("{scale:.digits$}");
        if text.parse::<f64>().ok().is_some_and(fits) {
            return text;
        }
    }
    format!("{scale:.17}")
}

fn grim_output(monitor: &WaylandMonitor) -> Result<RgbaImage, DesktopError> {
    grim_capture(&grim_args(monitor))
}

/// The whole exchange runs on its own thread and shares one deadline, so a
/// stalled accept queue cannot block that thread past `timeout` and a slow
/// connect does not get a fresh timeout for the reply.
fn request_within(
    socket: &std::path::Path,
    command: &str,
    timeout: Duration,
) -> Result<Vec<u8>, DesktopError> {
    let deadline = Instant::now() + timeout;
    let (done, answer) = mpsc::channel();
    let (socket, request) = (socket.to_path_buf(), command.to_owned());
    std::thread::spawn(move || {
        let _ = done.send(exchange_until(&socket, &request, deadline));
    });
    let wait = deadline.saturating_duration_since(Instant::now());
    match answer.recv_timeout(wait) {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(e)) => Err(DesktopError::Unavailable(format!(
            "Hyprland {command}: {e}"
        ))),
        Err(_) => Err(DesktopError::Unavailable(format!(
            "Hyprland {command}: no answer within {}s",
            timeout.as_secs_f32()
        ))),
    }
}

fn exchange_until(
    socket: &std::path::Path,
    request: &str,
    deadline: Instant,
) -> std::io::Result<Vec<u8>> {
    let mut stream = connect_until(socket, deadline)?;
    let remaining = || {
        let left = deadline.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    };
    let Some(left) = remaining() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Hyprland socket timed out",
        ));
    };
    stream.set_write_timeout(Some(left))?;
    stream.write_all(request.as_bytes())?;
    let mut reply = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if reply.len() as u64 >= MAX_REPLY {
            break;
        }
        let Some(left) = remaining() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Hyprland socket timed out",
            ));
        };
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = (MAX_REPLY as usize).saturating_sub(reply.len());
                reply.extend_from_slice(&buf[..n.min(room)]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Hyprland socket timed out",
                ));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(reply)
}

fn connect_until(path: &std::path::Path, deadline: Instant) -> std::io::Result<UnixStream> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `socket` just returned this descriptor and nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let (addr, len) = unix_addr(path)?;
    // A full accept queue blocks inside connect(). SO_SNDTIMEO is the wait
    // Linux applies to that call, so the connect shares the exchange deadline
    // instead of sitting in a detached thread forever.
    loop {
        set_sock_timeout(&fd, libc::SO_SNDTIMEO, deadline)?;
        let rc = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                len,
            )
        };
        if rc == 0 {
            return Ok(UnixStream::from(fd));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::EISCONN) {
            return Ok(UnixStream::from(fd));
        }
        if err.kind() == std::io::ErrorKind::TimedOut
            || matches!(
                err.raw_os_error(),
                Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK || code == libc::ETIMEDOUT
            )
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Hyprland socket connect timed out",
            ));
        }
        return Err(err);
    }
}

fn set_sock_timeout(
    fd: &impl std::os::fd::AsRawFd,
    opt: libc::c_int,
    deadline: Instant,
) -> std::io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Hyprland socket timed out",
        ));
    }
    let tv = libc::timeval {
        tv_sec: remaining.as_secs() as libc::time_t,
        tv_usec: remaining.subsec_micros() as libc::suseconds_t,
    };
    // SAFETY: `tv` is a valid timeval and outlives this call. `opt` is a
    // socket timeout option and `fd` is an open socket.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            opt,
            &tv as *const libc::timeval as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn unix_addr(path: &std::path::Path) -> std::io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid Hyprland socket path",
        ));
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Hyprland socket path is too long",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, &byte) in bytes.iter().enumerate() {
        addr.sun_path[i] = byte as libc::c_char;
    }
    let len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    Ok((addr, len))
}

/// The signature of the live Hyprland serving `wayland_display`, found by
/// looking in `$XDG_RUNTIME_DIR/hypr/`. With several candidates the most
/// recently started one wins.
fn discover_signature(
    runtime: &std::ffi::OsStr,
    wayland_display: &std::ffi::OsStr,
) -> Option<std::ffi::OsString> {
    std::fs::read_dir(PathBuf::from(runtime).join("hypr"))
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join(".socket.sock").exists())
        .filter(|entry| lock_matches_display(&entry.path().join("hyprland.lock"), wayland_display))
        .filter_map(|entry| {
            let started = entry
                .path()
                .join("hyprland.lock")
                .metadata()
                .ok()?
                .modified()
                .ok()?;
            Some((started, entry.file_name()))
        })
        .max_by_key(|(started, _)| *started)
        .map(|(_, name)| name)
}

/// `hyprland.lock` is `pid\n<wayland socket>\n`. The socket has to be the
/// display this process is on, not a parent Hyprland a nested compositor inherited.
fn lock_matches_display(lock: &std::path::Path, wayland_display: &std::ffi::OsStr) -> bool {
    let Ok(text) = std::fs::read_to_string(lock) else {
        return false;
    };
    let Some(socket) = text
        .lines()
        .nth(1)
        .map(str::trim)
        .filter(|line| !line.is_empty())
    else {
        return false;
    };
    let display = wayland_display.to_string_lossy();
    let display = display.trim();
    if display.is_empty() {
        return false;
    }
    let name = std::path::Path::new(display)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(display);
    socket == display || socket == name
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMonitor {
    name: String,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    scale: f64,
    #[serde(default)]
    transform: u8,
    #[serde(default)]
    disabled: bool,
    /// `"none"`, or the monitor being mirrored.
    #[serde(default)]
    mirror_of: Option<serde_json::Value>,
}

impl RawMonitor {
    fn usable(&self) -> bool {
        let mirrors = matches!(&self.mirror_of,
            Some(serde_json::Value::String(of)) if !of.is_empty() && of != "none");
        !self.disabled
            && !mirrors
            && !self.name.is_empty()
            && self.width > 0
            && self.height > 0
            && self.scale.is_normal()
            && self.scale > 0.0
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawWindow {
    address: String,
    #[serde(default = "yes")]
    mapped: bool,
    hidden: bool,
    at: [i32; 2],
    size: [i32; 2],
    class: String,
    title: String,
}

fn yes() -> bool {
    true
}

fn parse<T: serde::de::DeserializeOwned>(what: &str, reply: &[u8]) -> Result<T, DesktopError> {
    serde_json::from_slice(reply)
        .map_err(|e| DesktopError::Backend(format!("Hyprland {what}: {e}")))
}

/// Hyprland prints scales with two decimals, so an estimate that is not a
/// clean divisor can be this much short of the real scale.
const SCALE_ROUNDING: f64 = 0.005;

/// Facts for the shared `place_monitors`: native size (rotated for quarter
/// turns, since captures come out upright) and the layout rectangle.
fn place(raw: Vec<RawMonitor>) -> Result<Vec<WaylandMonitor>, DesktopError> {
    let live: Vec<RawMonitor> = raw.into_iter().filter(RawMonitor::usable).collect();
    if live.is_empty() {
        return Err(DesktopError::Unavailable(
            "Hyprland reports no enabled monitors".into(),
        ));
    }
    if let Some(twice) = live.iter().enumerate().find_map(|(i, m)| {
        live[..i]
            .iter()
            .any(|o| o.name == m.name)
            .then_some(&m.name)
    }) {
        return Err(DesktopError::Backend(format!(
            "Hyprland lists monitor {twice} twice"
        )));
    }
    let facts = |slack: f64| -> Vec<MonitorFact> {
        live.iter()
            .map(|m| {
                let native = if m.transform % 2 == 1 {
                    (m.height, m.width)
                } else {
                    (m.width, m.height)
                };
                // Logical size comes from the scale Hyprland committed to, not
                // from dividing pixels by the two-decimal printout. 2560 at
                // 4/3 prints as 1.33 and would otherwise look 1925 wide.
                let (width, height, scale) = match logical_size(native, m.scale) {
                    Some(exact) => exact,
                    None => {
                        let (width, height) = estimated_logical(native, m.scale, slack);
                        let scale = f64::from(native.0) / f64::from(width);
                        (width, height, scale)
                    }
                };
                MonitorFact {
                    logical: Rect {
                        x: m.x,
                        y: m.y,
                        width,
                        height,
                    },
                    name: m.name.clone(),
                    native,
                    scale,
                }
            })
            .collect()
    };
    let mut monitors = place_monitors(facts(0.0))?;
    if overlapping(&monitors).is_some() {
        // A scale that is not a clean divisor still has to be placed. Widen
        // it just enough that the rounded printout cannot overlap a neighbour.
        // Monitors with an exact logical size ignore the slack.
        monitors = place_monitors(facts(SCALE_ROUNDING))?;
    }
    if let Some((a, b)) = overlapping(&monitors) {
        return Err(DesktopError::Backend(format!(
            "Hyprland monitors {a} and {b} overlap in capture pixels"
        )));
    }
    Ok(monitors)
}

/// Hyprland snaps a scale to a multiple of 1/120 that divides the (transformed)
/// pixel size into whole logical pixels, then prints it with two decimals.
/// `Some` is that logical size and the scale itself. `None` means the printed
/// value is not such a divisor, so the caller has to estimate.
fn logical_size(native: (u32, u32), printed: f64) -> Option<(u32, u32, f64)> {
    if !printed.is_finite() || printed <= 0.0 {
        return None;
    }
    let center = (printed * 120.0).round() as i32;
    let mut best: Option<(f64, u32, u32)> = None;
    for n in (center - 2)..=(center + 2) {
        if n <= 0 {
            continue;
        }
        let scale = f64::from(n) / 120.0;
        if (scale * 100.0).round() != (printed * 100.0).round() {
            continue;
        }
        let w = f64::from(native.0) / scale;
        let h = f64::from(native.1) / scale;
        if (w - w.round()).abs() > 1e-3 || (h - h.round()).abs() > 1e-3 {
            continue;
        }
        let logical = (w.round() as u32, h.round() as u32);
        if logical.0 == 0 || logical.1 == 0 {
            continue;
        }
        let closer = best
            .map(|(prev, _, _)| (scale - printed).abs() < (prev - printed).abs())
            .unwrap_or(true);
        if closer {
            best = Some((scale, logical.0, logical.1));
        }
    }
    best.map(|(scale, w, h)| (w, h, scale))
}

fn estimated_logical(native: (u32, u32), printed: f64, slack: f64) -> (u32, u32) {
    let axis = |v: u32| {
        let units = f64::from(v) / (printed + slack);
        // The retry rounds down, to err on the side of a larger scale.
        (if slack > 0.0 {
            units.floor()
        } else {
            units.round()
        } as u32)
            .max(1)
    };
    (axis(native.0), axis(native.1))
}

fn overlapping(monitors: &[WaylandMonitor]) -> Option<(&str, &str)> {
    monitors.iter().enumerate().find_map(|(i, a)| {
        monitors[i + 1..]
            .iter()
            .find(|b| overlaps(a.info.bounds, b.info.bounds))
            .map(|b| (a.info.id.as_str(), b.info.id.as_str()))
    })
}

fn parse_active_window(
    reply: &[u8],
    monitors: &[WaylandMonitor],
) -> Result<Option<WindowInfo>, DesktopError> {
    let window: RawWindow = parse("activewindow", reply)?;
    // `{}` when nothing has focus.
    if window.address.is_empty() || !window.mapped || window.hidden {
        return Ok(None);
    }
    Ok(Some(WindowInfo {
        bounds: window_bounds(&window, monitors),
        app: (!window.class.is_empty()).then_some(window.class),
        title: window.title,
        id: window.address,
    }))
}

/// Windows live in logical layout units. Translate through the monitor under
/// the window's center, so the answer is in the same pixels as the capture.
fn window_bounds(window: &RawWindow, monitors: &[WaylandMonitor]) -> Option<Rect> {
    let [x, y] = window.at.map(f64::from);
    let [w, h] = window.size.map(f64::from);
    if w < 1.0 || h < 1.0 {
        return None;
    }
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let monitor = monitors.iter().find(|m| {
        let l = m.logical;
        cx >= f64::from(l.x)
            && cy >= f64::from(l.y)
            && cx < f64::from(l.x) + f64::from(l.width)
            && cy < f64::from(l.y) + f64::from(l.height)
    })?;
    let (l, b) = (monitor.logical, monitor.info.bounds);
    // Effective scale is native/logical on each axis. The printed scale is
    // only two decimals, so 2560/1.33 is 1925 and a window at x=1922 is
    // attributed to this monitor instead of the neighbour that starts at 1920.
    let scale_x = f64::from(b.width) / f64::from(l.width.max(1));
    let scale_y = f64::from(b.height) / f64::from(l.height.max(1));
    let to_px = |logical: f64, origin: f64, offset: i32, scale: f64| {
        offset + ((logical - origin) * scale).round() as i32
    };
    let (left, top) = (
        to_px(x, f64::from(l.x), b.x, scale_x),
        to_px(y, f64::from(l.y), b.y, scale_y),
    );
    Some(Rect {
        x: left,
        y: top,
        width: (to_px(x + w, f64::from(l.x), b.x, scale_x) - left).max(1) as u32,
        height: (to_px(y + h, f64::from(l.y), b.y, scale_y) - top).max(1) as u32,
    })
}

/// Answers each request on `.socket.sock` the way Hyprland does: read the
/// command, write the reply, close.
#[cfg(test)]
pub(super) fn serve(
    dir: &std::path::Path,
    reply: impl Fn(&str) -> Option<String> + Send + 'static,
) -> PathBuf {
    let socket = dir.join(".socket.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).unwrap();
            let command = String::from_utf8_lossy(&buf[..n]).into_owned();
            // No answer: close without a reply, like a compositor in trouble.
            if let Some(reply) = reply(&command) {
                let _ = stream.write_all(reply.as_bytes());
            }
        }
    });
    socket
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        os::unix::net::{UnixListener, UnixStream},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use serde_json::{Value, json};

    use super::*;

    fn monitor(name: &str, at: (i32, i32), size: (u32, u32), scale: f64) -> Value {
        json!({"name": name, "width": size.0, "height": size.1, "x": at.0, "y": at.1,
            "scale": scale, "transform": 0, "disabled": false, "mirrorOf": "none"})
    }

    /// The three-monitor desktop the Wayland work was developed against.
    fn three() -> Vec<Value> {
        vec![
            monitor("eDP-2", (1280, 1440), (2560, 1600), 1.0),
            monitor("DP-4", (0, 0), (3840, 2160), 1.5),
            monitor("DP-11", (2560, 0), (3840, 2160), 1.5),
        ]
    }

    fn try_placed(monitors: &[Value]) -> Result<Vec<WaylandMonitor>, DesktopError> {
        place(serde_json::from_value(json!(monitors)).unwrap())
    }

    fn placed(monitors: &[Value]) -> Vec<WaylandMonitor> {
        try_placed(monitors).unwrap()
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn bounds_of(monitors: &[WaylandMonitor]) -> Vec<(&str, Rect)> {
        monitors
            .iter()
            .map(|m| (m.info.id.as_str(), m.info.bounds))
            .collect()
    }

    fn assert_disjoint(monitors: &[WaylandMonitor]) {
        for (i, a) in monitors.iter().enumerate() {
            for b in &monitors[i + 1..] {
                assert!(
                    !overlaps(a.info.bounds, b.info.bounds),
                    "{} {:?} overlaps {} {:?}",
                    a.info.id,
                    a.info.bounds,
                    b.info.id,
                    b.info.bounds
                );
            }
        }
    }

    #[test]
    fn monitors_keep_their_native_size_and_their_layout_neighbours() {
        let monitors = placed(&three());
        assert_eq!(
            bounds_of(&monitors),
            [
                ("DP-4", rect(0, 0, 3840, 2160)),
                // Layout x 1280 and y 1440 times the largest scale, 1.5.
                ("eDP-2", rect(1920, 2160, 2560, 1600)),
                ("DP-11", rect(3840, 0, 3840, 2160)),
            ]
        );
        assert_eq!(monitors[1].info.scale_factor, 1.0);
        assert_disjoint(&monitors);
    }

    #[test]
    fn answers_do_not_depend_on_the_order_hyprland_lists_monitors() {
        let mut shuffled = three();
        shuffled.reverse();
        assert_eq!(placed(&three()), placed(&shuffled));
    }

    #[test]
    fn a_layout_that_starts_off_the_origin_is_moved_to_it() {
        let monitors = placed(&[monitor("DP-1", (-1920, -200), (1920, 1080), 1.0)]);
        assert_eq!(monitors[0].info.bounds, rect(0, 0, 1920, 1080));
    }

    #[test]
    fn quarter_turns_swap_width_and_height() {
        let mut turned = monitor("DP-2", (0, 0), (1920, 1080), 1.0);
        turned["transform"] = json!(3);
        let mut flipped = monitor("DP-3", (1080, 0), (1920, 1080), 1.0);
        flipped["transform"] = json!(4);
        let monitors = placed(&[turned, flipped]);
        assert_eq!(monitors[0].info.bounds, rect(0, 0, 1080, 1920));
        // Flipped without a turn keeps its shape.
        assert_eq!(monitors[1].info.bounds, rect(1080, 0, 1920, 1080));
    }

    #[test]
    fn disabled_mirrored_and_degenerate_monitors_are_left_out() {
        let mut off = monitor("DP-2", (1920, 0), (1920, 1080), 1.0);
        off["disabled"] = json!(true);
        let mut mirror = monitor("DP-3", (0, 0), (1920, 1080), 1.0);
        mirror["mirrorOf"] = json!("DP-1");
        let monitors = placed(&[
            monitor("DP-1", (0, 0), (1920, 1080), 1.0),
            off,
            mirror,
            monitor("DP-4", (0, 0), (1920, 1080), 0.0),
            monitor("DP-5", (0, 0), (1920, 1080), f64::MIN_POSITIVE / 2.0),
            monitor("", (0, 0), (1920, 1080), 1.0),
        ]);
        let names: Vec<_> = monitors.iter().map(|m| m.info.id.as_str()).collect();
        assert_eq!(names, ["DP-1"]);
    }

    #[test]
    fn no_monitors_and_unreadable_replies_are_errors() {
        assert!(matches!(try_placed(&[]), Err(DesktopError::Unavailable(_))));
        assert!(matches!(
            parse::<Vec<RawMonitor>>("monitors", b"not json"),
            Err(DesktopError::Backend(_))
        ));
    }

    #[test]
    fn duplicate_monitor_names_are_refused() {
        let err = try_placed(&[
            monitor("DP-1", (0, 0), (1920, 1080), 1.0),
            monitor("DP-1", (1920, 0), (1920, 1080), 1.0),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("DP-1"), "{err}");
    }

    // Review item 1: Hyprland prints fractional scales with two decimals.
    #[test]
    fn rounded_fractional_scales_do_not_make_neighbours_overlap() {
        // 4/3 arrives as 1.33: 1920 logical units are 2554 pixels at that
        // scale, six short of the 2560 the monitor really has.
        let monitors = placed(&[
            monitor("DP-1", (0, 0), (2560, 1440), 1.33),
            monitor("DP-2", (1920, 0), (1920, 1080), 1.0),
        ]);
        assert_disjoint(&monitors);
        assert_eq!(monitors[0].info.bounds, rect(0, 0, 2560, 1440));
        assert!(monitors[1].info.bounds.x >= 2560, "{monitors:?}");

        // 17/15 arrives as 1.13.
        let monitors = placed(&[
            monitor("DP-1", (0, 0), (1920, 1080), 1.13),
            monitor("DP-2", (1694, 0), (1920, 1080), 1.0),
        ]);
        assert_disjoint(&monitors);
    }

    #[test]
    fn a_layout_that_still_overlaps_is_refused_not_placed() {
        // Layout positions that put a second monitor inside the first, which
        // no rounding of scales explains.
        let err = try_placed(&[
            monitor("DP-1", (0, 0), (2560, 1440), 1.0),
            monitor("DP-2", (1000, 0), (1920, 1080), 1.0),
        ])
        .unwrap_err();
        assert!(
            matches!(err, DesktopError::Backend(_)) && err.to_string().contains("overlap"),
            "{err}"
        );
    }

    // Review item 3: grim never scales an output below 1.0 by itself.
    #[test]
    fn scales_below_one_keep_native_size_and_ask_grim_for_it() {
        let monitors = placed(&[
            monitor("DP-1", (0, 0), (1920, 1080), 0.75),
            monitor("DP-2", (2560, 0), (1920, 1080), 1.0),
        ]);
        assert_eq!(monitors[0].info.bounds, rect(0, 0, 1920, 1080));
        assert_eq!(monitors[0].info.scale_factor, 0.75);
        assert_disjoint(&monitors);
        assert_eq!(grim_args(&monitors[0]), ["-o", "DP-1", "-s", "0.75"]);
        assert_eq!(grim_args(&monitors[1]), ["-o", "DP-2"]);
        // Scales from 1.0 up are grim's default, so they stay unforced.
        assert_eq!(grim_args(&placed(&three())[0]), ["-o", "DP-4"]);
    }

    #[test]
    fn two_decimal_scales_follow_the_logical_size() {
        // 2/3 prints as 0.67. The layout is 2880x1620, and grim has to be
        // asked for that ratio. `-s 0.67` captures about 1930x1085.
        let low = placed(&[monitor("DP-1", (0, 0), (1920, 1080), 0.67)]);
        assert_eq!(low[0].logical, rect(0, 0, 2880, 1620));
        assert_eq!(low[0].info.bounds, rect(0, 0, 1920, 1080));
        let args = grim_args(&low[0]);
        assert_eq!(&args[..3], ["-o", "DP-1", "-s"]);
        assert_ne!(args[3], "0.67");
        let scale: f64 = args[3].parse().unwrap();
        let grim_px = |logical: u32| (f64::from(logical) * scale).trunc() as u32;
        assert_eq!(grim_px(2880), 1920);
        assert_eq!(grim_px(1620), 1080);

        // 4/3 prints as 1.33. Logical width is 1920, not 2560/1.33 = 1925.
        // A window at x=1922 belongs to the scale-2 neighbour (pixel x=3844),
        // not to this monitor (which would map it to about x=2556).
        let monitors = placed(&[
            monitor("DP-1", (0, 0), (2560, 1440), 1.33),
            monitor("DP-2", (1920, 0), (1920, 1080), 2.0),
        ]);
        assert_eq!(monitors[0].logical, rect(0, 0, 1920, 1080));
        assert_disjoint(&monitors);
        assert_eq!(
            bounds_at(&monitors, [1922, 10], [1, 1]),
            Some(rect(3844, 20, 2, 2))
        );
    }

    fn window_at(at: [i32; 2], size: [i32; 2]) -> String {
        json!({"address": "0xabc", "mapped": true, "hidden": false, "at": at, "size": size,
            "class": "zen", "title": "Notes"})
        .to_string()
    }

    fn bounds_at(monitors: &[WaylandMonitor], at: [i32; 2], size: [i32; 2]) -> Option<Rect> {
        parse_active_window(window_at(at, size).as_bytes(), monitors)
            .unwrap()
            .unwrap()
            .bounds
    }

    #[test]
    fn a_window_is_translated_through_the_monitor_under_its_center() {
        let monitors = placed(&three());
        // On DP-4 (scale 1.5, origin (0, 0)).
        assert_eq!(
            bounds_at(&monitors, [1284, 39], [1270, 1394]),
            Some(rect(1926, 59, 1905, 2091))
        );
        // On eDP-2 (scale 1): 20 and 60 logical units from its corner, which
        // sits at pixel (1920, 2160).
        assert_eq!(
            bounds_at(&monitors, [1300, 1500], [800, 600]),
            Some(rect(1940, 2220, 800, 600))
        );
        // Over no monitor, or empty: still a window, just nowhere to point at.
        assert_eq!(bounds_at(&monitors, [9000, 9000], [100, 100]), None);
        assert_eq!(bounds_at(&monitors, [0, 0], [0, 10]), None);
        let info = parse_active_window(window_at([1300, 1500], [8, 6]).as_bytes(), &monitors)
            .unwrap()
            .unwrap();
        assert_eq!(
            (info.id.as_str(), info.app.as_deref(), info.title.as_str()),
            ("0xabc", Some("zen"), "Notes")
        );
    }

    #[test]
    fn neighbouring_windows_share_an_edge_in_pixels() {
        let monitors = placed(&three());
        let a = bounds_at(&monitors, [1, 1], [1, 1]).unwrap();
        let b = bounds_at(&monitors, [2, 1], [1, 1]).unwrap();
        assert_eq!(a.x + a.width as i32, b.x, "{a:?} {b:?}");
    }

    #[test]
    fn nothing_focused_hidden_or_unmapped_is_no_window() {
        let monitors = placed(&three());
        assert_eq!(parse_active_window(b"{}", &monitors).unwrap(), None);
        for patch in [("hidden", json!(true)), ("mapped", json!(false))] {
            let mut w: Value = serde_json::from_str(&window_at([0, 0], [10, 10])).unwrap();
            w[patch.0] = patch.1;
            assert_eq!(
                parse_active_window(w.to_string().as_bytes(), &monitors).unwrap(),
                None
            );
        }
        assert!(parse_active_window(b"Invalid", &monitors).is_err());
    }

    /// A monitor's capture, filled with its name's last letter.
    fn solid(monitor: &WaylandMonitor) -> Result<RgbaImage, DesktopError> {
        let shade = monitor.info.id.bytes().last().unwrap_or(0);
        Ok(RgbaImage::from_pixel(
            monitor.info.bounds.width,
            monitor.info.bounds.height,
            image::Rgba([shade, 0, 0, 255]),
        ))
    }

    #[test]
    fn only_the_monitors_a_capture_touches_are_grabbed() {
        static GRABBED: AtomicUsize = AtomicUsize::new(0);
        let monitors = placed(&three());
        let hyprland = Hyprland::at(PathBuf::new(), |m| {
            GRABBED.fetch_add(1, Ordering::Relaxed);
            solid(m)
        });
        let image = hyprland
            .capture(&monitors, monitors[0].info.bounds)
            .unwrap();
        assert_eq!(GRABBED.load(Ordering::Relaxed), 1);
        assert_eq!(image.dimensions(), (3840, 2160));
        assert_eq!(image.get_pixel(0, 0).0, [b'4', 0, 0, 255]);
    }

    #[test]
    fn a_capture_that_straddles_monitors_takes_a_piece_of_each() {
        let monitors = placed(&three());
        let hyprland = Hyprland::at(PathBuf::new(), solid);
        // 100 columns on each side of the DP-4 / DP-11 seam at x = 3840.
        let image = hyprland.capture(&monitors, rect(3740, 0, 200, 50)).unwrap();
        assert_eq!(image.get_pixel(99, 0).0[0], b'4');
        assert_eq!(image.get_pixel(100, 0).0[0], b'1');
        // Below DP-4 but left of eDP-2 nothing is shown.
        let image = hyprland
            .capture(&monitors, rect(1900, 2150, 40, 20))
            .unwrap();
        assert_eq!(image.get_pixel(0, 0).0[0], b'4');
        assert_eq!(image.get_pixel(0, 15).0, [0, 0, 0, 255]);
        assert_eq!(image.get_pixel(39, 19).0[0], b'2');
    }

    #[test]
    fn captures_that_disagree_with_hyprland_are_refused_not_stretched() {
        let monitors = placed(&three());
        let wrong = Hyprland::at(PathBuf::new(), |_| Ok(RgbaImage::new(10, 10)));
        let err = wrong
            .capture(&monitors, monitors[0].info.bounds)
            .unwrap_err();
        assert!(err.to_string().contains("DP-4"), "{err}");
        let outside = Hyprland::at(PathBuf::new(), solid);
        let err = outside
            .capture(&monitors, rect(50_000, 0, 10, 10))
            .unwrap_err();
        assert!(matches!(err, DesktopError::Backend(_)));
        let missing = Hyprland::at(PathBuf::new(), |_| {
            Err(DesktopError::Unavailable("grim".into()))
        });
        let err = missing
            .capture(&monitors, monitors[0].info.bounds)
            .unwrap_err();
        assert!(matches!(err, DesktopError::Unavailable(_)));
    }

    #[test]
    fn a_missing_or_silent_compositor_is_unavailable_not_a_hang() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(".socket.sock");
        assert!(matches!(
            request_within(&socket, "j/monitors", Duration::from_millis(200)),
            Err(DesktopError::Unavailable(_))
        ));

        // Accepts and never answers.
        let listener = UnixListener::bind(&socket).unwrap();
        let held = std::thread::spawn(move || listener.accept().map(|(s, _)| s));
        let started = std::time::Instant::now();
        let err = request_within(&socket, "j/monitors", Duration::from_millis(200)).unwrap_err();
        assert!(matches!(err, DesktopError::Unavailable(_)), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(held);
    }

    #[test]
    fn a_stalled_accept_queue_cannot_outlive_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(".socket.sock");
        let listener = listen_with_backlog(&socket, 1);
        let held = fill_accept_queue(&socket);
        let queued = held.len();
        assert!(queued > 0, "accept queue never filled");
        let started = std::time::Instant::now();
        let err = request_within(&socket, "j/monitors", Duration::from_millis(200)).unwrap_err();
        let elapsed = started.elapsed();
        assert!(matches!(err, DesktopError::Unavailable(_)), "{err}");
        assert!(
            elapsed > Duration::from_millis(100) && elapsed < Duration::from_millis(800),
            "connect blocked past the deadline: {elapsed:?}"
        );
        // Closing a client does not dequeue it; accept does. After the
        // deadline the queue holds only those fillers. A connect that was
        // still blocked would complete as they are taken and add one more.
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
        listener.set_nonblocking(true).unwrap();
        let mut accepted = 0;
        loop {
            match listener.accept() {
                Ok(_) => accepted += 1,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(
            accepted, queued,
            "timed-out connect was still sitting in the accept queue"
        );
    }

    #[test]
    fn one_deadline_covers_the_connect_and_the_reply() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(".socket.sock");
        let listener = listen_with_backlog(&socket, 1);
        let held = fill_accept_queue(&socket);
        let queued = held.len();
        assert!(queued > 0, "accept queue never filled");
        let server = std::thread::spawn(move || {
            // The queue stays full until these fillers are accepted. Free it
            // after part of the budget is gone, then answer only after the
            // rest of a fresh read timeout would still allow it.
            std::thread::sleep(Duration::from_millis(150));
            drop(held);
            for _ in 0..queued {
                let _ = accept_within(&listener, Duration::from_millis(200));
            }
            let Some(mut stream) = accept_within(&listener, Duration::from_millis(400)) else {
                return;
            };
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf);
            std::thread::sleep(Duration::from_millis(120));
            let _ = stream.write_all(b"[]");
        });
        let started = std::time::Instant::now();
        let result = request_within(&socket, "j/monitors", Duration::from_millis(200));
        let elapsed = started.elapsed();
        let _ = server.join();
        assert!(
            result.is_err(),
            "exchange outran one deadline: {result:?} after {elapsed:?}"
        );
        assert!(
            elapsed > Duration::from_millis(150) && elapsed < Duration::from_millis(450),
            "deadline was not shared: {elapsed:?}"
        );
    }

    #[test]
    fn a_reply_is_read_only_up_to_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let socket = serve(dir.path(), |_| Some("x".repeat(MAX_REPLY as usize + 4096)));
        let reply = request_within(&socket, "j/monitors", TIMEOUT).unwrap();
        assert_eq!(reply.len() as u64, MAX_REPLY);
    }

    #[test]
    fn only_a_live_hyprland_session_is_detected() {
        let runtime = tempfile::tempdir().unwrap();
        let signature = std::ffi::OsString::from("abc_123");
        let runtime_dir = || Some(runtime.path().as_os_str().to_owned());
        let display = || Some(std::ffi::OsString::from("wayland-1"));
        assert!(Hyprland::from_vars(runtime_dir(), None, display()).is_none());
        assert!(Hyprland::from_vars(None, Some(signature.clone()), display()).is_none());
        assert!(Hyprland::from_vars(runtime_dir(), Some(signature.clone()), None).is_none());
        // Variables set but the socket is gone, e.g. a stale environment.
        assert!(Hyprland::from_vars(runtime_dir(), Some(signature.clone()), display()).is_none());

        let dir = runtime.path().join("hypr").join(&signature);
        std::fs::create_dir_all(&dir).unwrap();
        UnixListener::bind(dir.join(".socket.sock")).unwrap();
        // The socket alone is not enough: the lock has to name this display.
        assert!(Hyprland::from_vars(runtime_dir(), Some(signature.clone()), display()).is_none());
        std::fs::write(dir.join("hyprland.lock"), b"1\nwayland-1\n").unwrap();
        assert!(Hyprland::from_vars(runtime_dir(), Some(signature), display()).is_some());
    }

    #[test]
    fn a_scrubbed_environment_finds_the_session_by_its_display() {
        let runtime = tempfile::tempdir().unwrap();
        let make = |name: &str, display: &[u8]| {
            let dir = runtime.path().join("hypr").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            UnixListener::bind(dir.join(".socket.sock")).unwrap();
            std::fs::write(dir.join("hyprland.lock"), [b"1\n", display].concat()).unwrap();
        };
        make("other_1", b"wayland-9\n");
        let find = |display: &str| {
            discover_signature(runtime.path().as_os_str(), std::ffi::OsStr::new(display))
        };
        assert_eq!(find("wayland-1"), None);
        make("mine_2", b"wayland-1\n");
        assert_eq!(find("wayland-1"), Some("mine_2".into()));
        assert_eq!(find("wayland-9"), Some("other_1".into()));
        assert_eq!(find("wayland-3"), None);
    }

    #[test]
    fn a_nested_display_does_not_inherit_the_parent_hyprland_socket() {
        let runtime = tempfile::tempdir().unwrap();
        let his = std::ffi::OsString::from("abc_123");
        let dir = runtime.path().join("hypr").join(&his);
        std::fs::create_dir_all(&dir).unwrap();
        UnixListener::bind(dir.join(".socket.sock")).unwrap();
        // Parent Hyprland is wayland-1. Nested Sway is wayland-2 and only has WL-1.
        std::fs::write(dir.join("hyprland.lock"), b"42\nwayland-1\n").unwrap();
        let runtime_dir = || Some(runtime.path().as_os_str().to_owned());
        let signature = || Some(his.clone());
        assert!(
            Hyprland::from_vars(runtime_dir(), signature(), Some("wayland-1".into())).is_some()
        );
        assert!(
            Hyprland::from_vars(
                runtime_dir(),
                signature(),
                Some("/run/user/1000/wayland-1".into())
            )
            .is_some()
        );
        assert!(
            Hyprland::from_vars(runtime_dir(), signature(), Some("wayland-2".into())).is_none(),
            "nested WAYLAND_DISPLAY must not enable Hyprland typed capture"
        );
        assert!(Hyprland::from_vars(runtime_dir(), signature(), Some("WL-1".into())).is_none());
    }

    // The driver, against a socket that counts what it is asked.

    /// Two small monitors: `A` at scale 2 and `B` at scale 1 beside it.
    fn small_pair() -> String {
        json!([
            monitor("A", (0, 0), (1280, 720), 2.0),
            monitor("B", (640, 0), (640, 480), 1.0),
        ])
        .to_string()
    }

    const FOCUS: &str = r#"{"address": "0x1", "at": [10, 10], "size": [100, 50],
        "class": "kitty", "title": "~"}"#;

    fn desktop(socket: PathBuf) -> WaylandDesktop {
        let bounds = rect(0, 0, 1, 1);
        WaylandDesktop {
            core: Arc::default(),
            monitors: Arc::new(Mutex::new(vec![WaylandMonitor {
                info: MonitorInfo {
                    id: "wayland".into(),
                    bounds,
                    scale_factor: 1.0,
                    primary: true,
                },
                logical: bounds,
            }])),
            capture: Arc::new(Mutex::new(CaptureTool::Grim)),
            hyprland: Some(Hyprland::at(socket, solid)),
            input: None,
        }
    }

    fn whole_desktop() -> CaptureRequest {
        CaptureRequest {
            monitor_id: None,
            max_size: None,
        }
    }

    #[test]
    fn hyprland_supplies_typed_monitors_and_the_focused_window() {
        let dir = tempfile::tempdir().unwrap();
        let socket = serve(dir.path(), |command| match command {
            "j/monitors" => Some(small_pair()),
            "j/activewindow" => Some(FOCUS.into()),
            other => panic!("unexpected request {other:?}"),
        });
        let d = desktop(socket);
        let monitors = d.monitors().unwrap();
        let seen: Vec<_> = monitors
            .iter()
            .map(|m| (m.id.as_str(), m.scale_factor, m.primary))
            .collect();
        assert_eq!(seen, [("A", 2.0, true), ("B", 1.0, false)]);
        // Stable between calls, which the driver relies on to spot changes.
        assert_eq!(monitors, d.monitors().unwrap());
        let window = d.active_window().unwrap().unwrap();
        assert_eq!(
            (window.app.as_deref(), window.title.as_str(), window.bounds),
            (Some("kitty"), "~", Some(rect(20, 20, 200, 100)))
        );
    }

    // Review item 2: one observation, one snapshot.
    #[tokio::test]
    async fn an_observation_asks_hyprland_once_and_rechecks_monitors_once() {
        let dir = tempfile::tempdir().unwrap();
        let asked = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (monitor_requests, window_requests) = asked.clone();
        let socket = serve(dir.path(), move |command| match command {
            "j/monitors" => {
                monitor_requests.fetch_add(1, Ordering::Relaxed);
                Some(small_pair())
            }
            "j/activewindow" => {
                window_requests.fetch_add(1, Ordering::Relaxed);
                Some(FOCUS.into())
            }
            other => panic!("unexpected request {other:?}"),
        });
        let d = desktop(socket);
        let observation = DesktopBackend::observe(&d, whole_desktop()).await.unwrap();
        assert_eq!(observation.frame.dimensions(), (1920, 720));
        assert_eq!(observation.active_window.unwrap().title, "~");
        // Taken first, then again at the end to notice a hotplug.
        assert_eq!(asked.0.load(Ordering::Relaxed), 2);
        assert_eq!(asked.1.load(Ordering::Relaxed), 1);
    }

    /// Hyprland answers the first `j/monitors` request and then goes quiet.
    fn answers_monitors_once(dir: &std::path::Path) -> (PathBuf, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let seen = asked.clone();
        let socket = serve(dir, move |command| match command {
            "j/monitors" => (seen.fetch_add(1, Ordering::Relaxed) == 0).then(small_pair),
            _ => Some(FOCUS.into()),
        });
        (socket, asked)
    }

    #[test]
    fn a_capture_reuses_the_snapshot_instead_of_asking_hyprland_again() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, asked) = answers_monitors_once(dir.path());
        let d = desktop(socket);
        let monitors = d.monitors().unwrap();
        assert_eq!(monitors.len(), 2);
        // A second query would find Hyprland silent and widen the capture
        // into one whole-desktop grim.
        let image = d.capture(monitors[0].bounds).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [b'A', 0, 0, 255]);
        assert_eq!(asked.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn an_observation_fails_instead_of_accepting_a_frame_when_monitors_change_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, _) = answers_monitors_once(dir.path());
        let d = desktop(socket);
        // Captured per output from the snapshot, then the closing check finds
        // Hyprland gone quiet and the monitors different.
        let err = DesktopBackend::observe(&d, whole_desktop())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("capture geometry"), "{err}");
        assert_eq!(d.monitors().unwrap()[0].id, "wayland");
        assert_eq!(d.active_window().unwrap(), None);
    }

    #[test]
    fn a_silent_hyprland_degrades_to_one_monitor_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let d = desktop(dir.path().join(".socket.sock"));
        let monitors = d.monitors().unwrap();
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].id, "wayland");
        assert!(!d.hyprland.as_ref().unwrap().typed.load(Ordering::Relaxed));
        assert_eq!(d.active_window().unwrap(), None);
    }

    #[test]
    fn a_cloned_driver_cannot_flip_another_observations_capture() {
        let dir = tempfile::tempdir().unwrap();
        let socket = serve(dir.path(), |command| match command {
            "j/monitors" => Some(small_pair()),
            _ => Some(FOCUS.into()),
        });
        let first = desktop(socket);
        assert_eq!(first.monitors().unwrap().len(), 2);
        let second = first.clone();
        // The second observation degraded. That must not push the first onto
        // whole-desktop grim.
        second
            .hyprland
            .as_ref()
            .unwrap()
            .typed
            .store(false, Ordering::Relaxed);
        *second.monitors.lock().unwrap() = vec![single_monitor(&[])];
        let image = first.capture(rect(0, 0, 10, 10)).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [b'A', 0, 0, 255]);
        assert!(
            first
                .hyprland
                .as_ref()
                .unwrap()
                .typed
                .load(Ordering::Relaxed)
        );
        assert!(
            !second
                .hyprland
                .as_ref()
                .unwrap()
                .typed
                .load(Ordering::Relaxed)
        );
    }

    fn listen_with_backlog(path: &std::path::Path, backlog: i32) -> UnixListener {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: `socket` just returned this descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let (addr, len) = unix_addr(path).unwrap();
        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                len,
            )
        };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        let rc = unsafe { libc::listen(fd.as_raw_fd(), backlog) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        UnixListener::from(fd)
    }

    fn accept_within(listener: &UnixListener, timeout: Duration) -> Option<UnixStream> {
        use std::os::fd::AsRawFd;

        let mut pollfd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: `pollfd` is one open listener for the duration of the call.
        let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
        if ready <= 0 {
            return None;
        }
        listener.accept().ok().map(|(stream, _)| stream)
    }

    /// Connected clients sitting in the accept queue, enough that another
    /// connect has to wait.
    fn fill_accept_queue(path: &std::path::Path) -> Vec<UnixStream> {
        let mut held = Vec::new();
        for _ in 0..64 {
            match connect_until(path, std::time::Instant::now() + Duration::from_millis(40)) {
                Ok(stream) => held.push(stream),
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return held,
                Err(e) => panic!("probe connect: {e}"),
            }
        }
        panic!("accept queue did not fill");
    }
}
