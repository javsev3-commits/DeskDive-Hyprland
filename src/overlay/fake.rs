use std::sync::{Arc, Mutex};

use super::{native::Events, render::Renderer, *};

#[derive(Clone, Copy, Default)]
pub struct NoopOverlay;

impl NoopOverlay {
    pub fn new() -> Self {
        Self
    }
}

impl Overlay for NoopOverlay {
    fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        Box::pin(futures::stream::pending())
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct State {
    scene: Option<Scene>,
    hides: usize,
}

/// No display is needed. Pixel rendering is opt-in so control tests do not
/// incur font discovery or allocate a full screen for every scene.
#[derive(Default, Clone)]
pub struct FakeOverlay {
    state: Arc<Mutex<State>>,
    events: Events,
}

impl FakeOverlay {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn scene(&self) -> Option<Scene> {
        self.state.lock().unwrap().scene.clone()
    }

    pub fn is_hidden(&self) -> bool {
        self.state.lock().unwrap().hides > 0
    }

    pub fn emit(&self, event: OverlayEvent) {
        self.events.send(event);
    }

    pub fn click(&self, x: i32, y: i32) {
        let state = self.state.lock().unwrap();
        if state.hides == 0
            && let Some(scene) = &state.scene
            && let Some(event) =
                PillLayout::new(scene, scene.bounds).hit_test(&scene.pill, x, y, Instant::now())
        {
            self.emit(event);
        }
    }

    pub fn render(&self) -> Result<Option<RenderedScene>, OverlayError> {
        let state = self.state.lock().unwrap();
        if state.hides != 0 {
            return Ok(None);
        }
        let Some(scene) = state.scene.clone() else {
            return Ok(None);
        };
        drop(state);
        Renderer::new()
            .render(&scene, scene.bounds, scene.bounds, "", DEFAULT_TOP_OFFSET)
            .map(Some)
    }
}

impl Overlay for FakeOverlay {
    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            self.state.lock().unwrap().scene = Some(scene);
            Ok(())
        })
    }
    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        self.events.stream()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            self.state.lock().unwrap().hides += 1;
            Ok(())
        })
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.hides = state.hides.saturating_sub(1);
            Ok(())
        })
    }
}
