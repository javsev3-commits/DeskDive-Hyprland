use futures::{future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::Instant;

use crate::desktop::{NormPoint, Rect};

mod fake;
mod layout;
#[cfg(target_os = "macos")]
mod macos;
mod native;
mod render;
#[cfg(target_os = "windows")]
mod win32;
#[cfg(target_os = "linux")]
mod x11;

pub use fake::{FakeOverlay, NoopOverlay};
pub use layout::{DEFAULT_TOP_OFFSET, PillLayout};
#[cfg(target_os = "macos")]
pub use macos::run_with_appkit;
pub use native::NativeOverlay;
#[cfg(target_os = "linux")]
pub use native::NativeOverlay as X11Overlay;
pub use render::RenderedScene;

/// The HUD for this machine. On Linux it follows the same session decision as
/// the desktop backend, so the two can never disagree about which display
/// server they are on.
pub fn platform_overlay() -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    platform_overlay_with_top_offset(DEFAULT_TOP_OFFSET)
}

pub fn platform_overlay_with_top_offset(
    top_offset: u32,
) -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    #[cfg(target_os = "linux")]
    if lacks_native_overlay(&crate::session::resolve()) {
        // A capture-only session still works, for example over MCP, so run
        // without a HUD instead of failing.
        tracing::warn!("No on-screen overlay on native Wayland yet. Continuing without one.");
        return Ok(std::sync::Arc::new(NoopOverlay));
    }
    Ok(std::sync::Arc::new(NativeOverlay::with_top_offset(
        top_offset,
    )?))
}

/// True when DeskDive will drive native Wayland, which has no HUD yet. A Wayland
/// desktop driven through XWayland uses the X11 HUD like any X11 session.
#[cfg(target_os = "linux")]
fn lacks_native_overlay(outcome: &crate::session::Outcome) -> bool {
    use crate::session::{Outcome, Session};
    matches!(outcome, Outcome::Ready { control, .. } if control.backend == Session::Wayland)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::session::{Control, How, Outcome, Session};

    fn ready(session: Session, backend: Session) -> Outcome {
        Outcome::Ready {
            session,
            how: How::Remembered,
            control: Control {
                backend,
                note: None,
            },
        }
    }

    #[test]
    fn only_native_wayland_runs_without_a_hud() {
        assert!(lacks_native_overlay(&ready(
            Session::Wayland,
            Session::Wayland
        )));
        assert!(!lacks_native_overlay(&ready(Session::X11, Session::X11)));
        // Wayland detected, driven through XWayland: the X11 HUD applies.
        assert!(!lacks_native_overlay(&ready(
            Session::Wayland,
            Session::X11
        )));
        // Nothing to drive means no decision here; the X11 overlay reports why.
        assert!(!lacks_native_overlay(&Outcome::Headless));
        assert!(!lacks_native_overlay(&Outcome::Unsupported {
            session: Session::Wayland,
            how: How::Remembered,
            reason: String::new(),
        }));
    }
}

pub trait Overlay: Send + Sync {
    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>>;
    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>>;
    /// Paired with restore_after_capture even if the capture itself fails.
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>>;
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub revision: u64,
    /// Reference rectangle for normalized points on the annotation canvas.
    pub bounds: Rect,
    pub shapes: Vec<OverlayShape>,
    pub pill: PillState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayShape {
    Circle { center: NormPoint, radius_px: f64 },
    Box { bounds: Rect },
    Arrow { from: NormPoint, to: NormPoint },
    Label { at: NormPoint, text: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PillState {
    Ready,
    Listening,
    Running,
    Paused,
    Editing,
    Reviewing(ReviewPrompt),
    Terminated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewPrompt {
    pub review_id: u64,
    pub summary: String,
    pub deadline: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayEvent {
    StopClicked,
    ConfirmClicked(u64),
    CancelClicked(u64),
    BeginEdit,
    CancelEdit,
    SubmitCommand(String),
    ResumeClicked,
}

#[derive(Debug, Error)]
pub enum OverlayError {
    #[error("Overlay unavailable: {0}")]
    Unavailable(String),
    #[error("Overlay operation failed: {0}")]
    Backend(String),
}
