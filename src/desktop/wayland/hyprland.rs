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
    sync::{Arc, atomic::AtomicBool, mpsc},
    time::Duration,
};

use serde::Deserialize;

use super::*;

const TIMEOUT: Duration = Duration::from_secs(2);
/// Replies are a few KiB; anything near this is not Hyprland talking.
const MAX_REPLY: u64 = 1 << 20;

type Grab = fn(&WaylandMonitor) -> Result<RgbaImage, DesktopError>;

#[derive(Clone)]
pub(super) struct Hyprland {
    socket: PathBuf,
    /// Whether the monitors in the driver's snapshot came from Hyprland.
    pub typed: Arc<AtomicBool>,
    grab: Grab,
}

impl Hyprland {
    /// `None` outside a Hyprland session, or when its socket is gone.
    pub fn from_env() -> Option<Self> {
        Self::from_vars(
            std::env::var_os("XDG_RUNTIME_DIR"),
            std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE"),
        )
    }

    fn from_vars(
        runtime: Option<std::ffi::OsString>,
        signature: Option<std::ffi::OsString>,
    ) -> Option<Self> {
        let socket = PathBuf::from(runtime?)
            .join("hypr")
            .join(signature?)
            .join(".socket.sock");
        socket.exists().then(|| Self::at(socket, grim_output))
    }

    pub(super) fn at(socket: PathBuf, grab: Grab) -> Self {
        Self {
            socket,
            typed: Arc::new(AtomicBool::new(true)),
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

/// `grim` arguments selecting one output at its native size. grim's own
/// scaling never goes below 1.0, so a smaller output scale has to be passed.
fn grim_args(monitor: &WaylandMonitor) -> Vec<String> {
    let mut args = vec!["-o".into(), monitor.info.id.clone()];
    if monitor.info.scale_factor < 1.0 {
        args.extend(["-s".into(), monitor.info.scale_factor.to_string()]);
    }
    args
}

fn grim_output(monitor: &WaylandMonitor) -> Result<RgbaImage, DesktopError> {
    grim_capture(&grim_args(monitor))
}

/// The whole exchange runs on its own thread so that even a connect to a
/// wedged compositor cannot hold the caller past `timeout`.
fn request_within(
    socket: &std::path::Path,
    command: &str,
    timeout: Duration,
) -> Result<Vec<u8>, DesktopError> {
    let (done, answer) = mpsc::channel();
    let (socket, request) = (socket.to_path_buf(), command.to_owned());
    std::thread::spawn(move || {
        let exchange = || -> std::io::Result<Vec<u8>> {
            let mut stream = UnixStream::connect(socket)?;
            stream.set_write_timeout(Some(timeout))?;
            stream.set_read_timeout(Some(timeout))?;
            stream.write_all(request.as_bytes())?;
            let mut reply = Vec::new();
            stream.take(MAX_REPLY).read_to_end(&mut reply)?;
            Ok(reply)
        };
        let _ = done.send(exchange());
    });
    match answer.recv_timeout(timeout) {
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

/// Hyprland prints scales with two decimals, so the real one can be this much
/// larger than what it reports.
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
                let logical = |v: u32| {
                    let units = f64::from(v) / (m.scale + slack);
                    // The retry rounds down, to err on the side of larger scales.
                    (if slack > 0.0 {
                        units.floor()
                    } else {
                        units.round()
                    } as u32)
                        .max(1)
                };
                MonitorFact {
                    logical: Rect {
                        x: m.x,
                        y: m.y,
                        width: logical(native.0),
                        height: logical(native.1),
                    },
                    name: m.name.clone(),
                    native,
                    scale: m.scale,
                }
            })
            .collect()
    };
    let mut monitors = place_monitors(facts(0.0))?;
    if overlapping(&monitors).is_some() {
        // Placement scales layout positions by native/logical, and a rounded
        // scale makes the logical size look larger than it is. Assume the
        // largest scale that would still print the same.
        monitors = place_monitors(facts(SCALE_ROUNDING))?;
    }
    if let Some((a, b)) = overlapping(&monitors) {
        return Err(DesktopError::Backend(format!(
            "Hyprland monitors {a} and {b} overlap in capture pixels"
        )));
    }
    Ok(monitors)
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
    let (l, b, scale) = (
        monitor.logical,
        monitor.info.bounds,
        monitor.info.scale_factor,
    );
    let to_px = |logical: f64, origin: f64, offset: i32| {
        offset + ((logical - origin) * scale).round() as i32
    };
    let (left, top) = (to_px(x, f64::from(l.x), b.x), to_px(y, f64::from(l.y), b.y));
    Some(Rect {
        x: left,
        y: top,
        width: (to_px(x + w, f64::from(l.x), b.x) - left).max(1) as u32,
        height: (to_px(y + h, f64::from(l.y), b.y) - top).max(1) as u32,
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
        os::unix::net::UnixListener,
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
        assert!(Hyprland::from_vars(runtime_dir(), None).is_none());
        assert!(Hyprland::from_vars(None, Some(signature.clone())).is_none());
        // Variables set but the socket is gone, e.g. a stale environment.
        assert!(Hyprland::from_vars(runtime_dir(), Some(signature.clone())).is_none());

        let dir = runtime.path().join("hypr").join(&signature);
        std::fs::create_dir_all(&dir).unwrap();
        UnixListener::bind(dir.join(".socket.sock")).unwrap();
        assert!(Hyprland::from_vars(runtime_dir(), Some(signature)).is_some());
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
}
