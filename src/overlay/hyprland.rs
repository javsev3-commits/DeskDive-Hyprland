//! A small HUD for Hyprland: Confirm and Stop without a custom surface.
//!
//! * Confirm: a destructive action opens a blocking `zenity` question owned by
//!   the compositor, not by the model. Closing it, denying it, or letting the
//!   review deadline pass all cancel the action.
//! * Stop: `touch $XDG_RUNTIME_DIR/deskdive.stop` (bind it to a key, see
//!   docs/hyprland-input.md). The controller treats it like the Stop button.
//!   `deskdive.resume` does the same for Resume.
//! * Status: a desktop notification when DeskDive starts acting.
//!
//! Annotations are not drawn; this overlay is only the safety surface. Without
//! `zenity` the overlay is not created and reviews time out as denied.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use tokio::sync::broadcast;

use super::{Overlay, OverlayError, OverlayEvent, PillState, Scene};

const POLL: Duration = Duration::from_millis(100);

pub struct HyprlandOverlay {
    events: broadcast::Sender<OverlayEvent>,
    /// The review currently on screen, 0 when none. A dialog whose id is no
    /// longer current is closed.
    review: Arc<AtomicU64>,
    last: Mutex<Option<PillState>>,
    alive: Arc<AtomicBool>,
}

impl Drop for HyprlandOverlay {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
    }
}

impl HyprlandOverlay {
    pub fn new() -> Result<Self, OverlayError> {
        // The signature variable is often missing when a host launches DeskDive,
        // so look for Hyprland's runtime directory instead.
        if !Self::runtime_dir().join("hypr").is_dir() {
            return Err(OverlayError::Unavailable("not a Hyprland session".into()));
        }
        if which("zenity").is_none() {
            return Err(OverlayError::Unavailable(
                "zenity is required for the Hyprland confirmation dialog".into(),
            ));
        }
        let (events, _) = broadcast::channel(16);
        let overlay = Self {
            events,
            review: Arc::new(AtomicU64::new(0)),
            last: Mutex::new(None),
            alive: Arc::new(AtomicBool::new(true)),
        };
        overlay.watch_control_files();
        Ok(overlay)
    }

    fn runtime_dir() -> PathBuf {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
    }

    fn watch_control_files(&self) {
        let (stop, resume) = (
            Self::runtime_dir().join("deskdive.stop"),
            Self::runtime_dir().join("deskdive.resume"),
        );
        let _ = (std::fs::remove_file(&stop), std::fs::remove_file(&resume));
        let tx = self.events.clone();
        let alive = Arc::clone(&self.alive);
        std::thread::spawn(move || {
            while alive.load(Ordering::SeqCst) {
                std::thread::sleep(POLL);
                if std::fs::remove_file(&stop).is_ok() {
                    let _ = tx.send(OverlayEvent::StopClicked);
                }
                if std::fs::remove_file(&resume).is_ok() {
                    let _ = tx.send(OverlayEvent::ResumeClicked);
                }
            }
        });
    }

    fn ask(&self, review_id: u64, summary: &str, timeout: Duration) {
        self.review.store(review_id, Ordering::SeqCst);
        let current = Arc::clone(&self.review);
        let tx = self.events.clone();
        let text = format!(
            "DeskDive wants to do this on your desktop:\n\n{summary}\n\nAllow it?"
        );
        let secs = timeout.as_secs().max(1).to_string();
        std::thread::spawn(move || {
            let child = Command::new("zenity")
                .args(["--question", "--title=DeskDive: confirm action", "--ok-label=Allow", "--cancel-label=Deny", "--default-cancel", "--width=440", "--timeout", &secs])
                .arg(format!("--text={text}"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            let allowed = match child {
                Ok(mut child) => wait_unless_superseded(&mut child, &current, review_id),
                Err(_) => false,
            };
            // A superseded review has already been answered or cancelled.
            if current.load(Ordering::SeqCst) == review_id {
                let _ = tx.send(if allowed {
                    OverlayEvent::ConfirmClicked(review_id)
                } else {
                    OverlayEvent::CancelClicked(review_id)
                });
            }
        });
    }
}

fn wait_unless_superseded(child: &mut Child, current: &AtomicU64, review_id: u64) -> bool {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if current.load(Ordering::SeqCst) != review_id => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Ok(None) => std::thread::sleep(POLL),
            Err(_) => return false,
        }
    }
}

fn which(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(program))
            .find(|path| path.is_file())
    })
}

fn notify(body: &str) {
    let _ = Command::new("notify-send")
        .args(["-a", "DeskDive", "-t", "4000", "DeskDive", body])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|mut child| std::thread::spawn(move || child.wait()));
}

impl Overlay for HyprlandOverlay {
    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        let pill = scene.pill;
        async move {
            let mut last = self.last.lock().unwrap();
            if last.as_ref() != Some(&pill) {
                match &pill {
                    PillState::Reviewing(prompt) => {
                        let left = prompt
                            .deadline
                            .saturating_duration_since(tokio::time::Instant::now());
                        self.ask(prompt.review_id, &prompt.summary, left);
                    }
                    other => {
                        self.review.store(0, Ordering::SeqCst);
                        if matches!(other, PillState::Running) && !matches!(last.as_ref(), Some(PillState::Running)) {
                            notify("Controlling your desktop. Press your stop hotkey to halt it.");
                        }
                        if matches!(other, PillState::Terminated) {
                            notify("Stopped.");
                        }
                    }
                }
                *last = Some(pill);
            }
            Ok(())
        }
        .boxed()
    }

    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        let rx = self.events.subscribe();
        futures::stream::unfold(rx, |mut rx| async move {
            loop {
                match rx.recv().await {
                    Ok(event) => return Some((Ok(event), rx)),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
        .boxed()
    }

    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        async { Ok(()) }.boxed()
    }

    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        async { Ok(()) }.boxed()
    }
}
