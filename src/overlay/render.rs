//! Both native windows and the in-memory preview use premultiplied RGBA.

use cosmic_text::{
    Align, Attrs, Buffer, Color, Ellipsize, EllipsizeHeightLimit, FontSystem, Metrics, Shaping,
    SwashCache, Weight, Wrap,
};
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

use super::*;
use crate::ui_copy::*;

const INK: Color = Color::rgb(244, 241, 234);
const MUTED: Color = Color::rgb(156, 160, 168);
const ACCENT: Color = Color::rgb(217, 78, 40);
const DARK: Color = Color::rgba(20, 21, 24, 248);
const RIM: Color = Color::rgba(47, 50, 56, 220);
const WHITE: Color = Color::rgb(255, 255, 255);

pub struct RenderedScene {
    pub canvas: Pixmap,
    pub pill: Pixmap,
    pub layout: PillLayout,
}

pub(super) struct Renderer {
    fonts: FontSystem,
    cache: SwashCache,
}

fn paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.r(), color.g(), color.b(), color.a());
    paint
}

fn stroke(pixels: &mut Pixmap, path: &Path, color: Color, width: f32) {
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    pixels.stroke_path(path, &paint(color), &stroke, Transform::identity(), None);
}

fn outline(canvas: &mut Pixmap, path: &Path) {
    stroke(canvas, path, Color::rgba(17, 18, 20, 210), 5.0);
    stroke(canvas, path, ACCENT, 2.5);
}

fn fill(pixels: &mut Pixmap, path: &Path, color: Color) {
    pixels.fill_path(
        path,
        &paint(color),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

fn rounded(b: Rect, radius: f32) -> Option<Path> {
    let (x, y, w, h) = (b.x as f32, b.y as f32, b.width as f32, b.height as f32);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w.min(h) * 0.5);
    let mut p = PathBuilder::new();
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.quad_to(x + w, y, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.quad_to(x + w, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.quad_to(x, y + h, x, y + h - r);
    p.line_to(x, y + r);
    p.quad_to(x, y, x + r, y);
    p.close();
    p.finish()
}

fn inset(b: Rect, dx: u32, dy: u32) -> Rect {
    Rect {
        x: b.x.saturating_add_unsigned(dx),
        y: b.y.saturating_add_unsigned(dy),
        width: b.width.saturating_sub(2 * dx),
        height: b.height.saturating_sub(2 * dy),
    }
}

fn raster(bounds: Rect) -> Result<Pixmap, OverlayError> {
    Pixmap::new(bounds.width, bounds.height)
        .ok_or_else(|| OverlayError::Backend(format!("pixmap {bounds:?}")))
}

fn arrow(a: (f32, f32), b: (f32, f32)) -> Option<Path> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx.hypot(dy);
    if len < 1.0 {
        return PathBuilder::from_circle(a.0, a.1, 2.0);
    }
    let (ux, uy) = (dx / len, dy / len);
    let head = (0.42 * len).min(18.0);
    let mut p = PathBuilder::new();
    p.move_to(a.0, a.1);
    p.line_to(b.0, b.1);
    for side in [-0.55, 0.55] {
        p.move_to(b.0, b.1);
        p.line_to(b.0 - head * (ux + side * uy), b.1 - head * (uy - side * ux));
    }
    p.finish()
}

impl Renderer {
    pub(super) fn new() -> Self {
        Self {
            fonts: FontSystem::new(),
            cache: SwashCache::new(),
        }
    }

    /// Source-over compositing into the premultiplied tiny-skia byte buffer.
    fn text(
        &mut self,
        pixels: &mut Pixmap,
        b: Rect,
        text: &str,
        color: Color,
        style: (f32, Weight, Align),
        editing: bool,
    ) -> i32 {
        if b.width == 0 || b.height == 0 || text.is_empty() {
            return 0;
        }
        let (size, weight, align) = style;
        let mut buffer = Buffer::new_empty(Metrics::new(size, b.height as f32));
        buffer.set_size(Some(b.width as f32), Some(b.height as f32));
        buffer.set_wrap(Wrap::None);
        let limit = EllipsizeHeightLimit::Lines(1);
        buffer.set_ellipsize(if editing {
            Ellipsize::Start(limit)
        } else {
            Ellipsize::End(limit)
        });
        buffer.set_text(
            text.lines().next().unwrap_or_default(),
            &Attrs::new().weight(weight),
            Shaping::Advanced,
            Some(align),
        );
        buffer.shape_until_scroll(&mut self.fonts, false);
        let width = buffer
            .layout_runs()
            .next()
            .map_or(0, |r| r.line_w.ceil() as i32);
        let (pw, ph) = (pixels.width() as i32, pixels.height() as i32);
        let dst = pixels.data_mut();
        buffer.draw(&mut self.fonts, &mut self.cache, color, |x, y, w, h, c| {
            for py in y..y + h as i32 {
                for px in x..x + w as i32 {
                    let (dx, dy) = (b.x + px, b.y + py);
                    if px < 0
                        || py < 0
                        || px >= b.width as i32
                        || py >= b.height as i32
                        || !(0..pw).contains(&dx)
                        || !(0..ph).contains(&dy)
                    {
                        continue;
                    }
                    let i = 4 * (dy as usize * pw as usize + dx as usize);
                    let alpha = u32::from(c.a());
                    for (d, s) in dst[i..i + 4].iter_mut().zip([c.r(), c.g(), c.b(), 255]) {
                        *d = ((u32::from(s) * alpha + u32::from(*d) * (255 - alpha) + 127) / 255)
                            as u8;
                    }
                }
            }
        });
        width
    }

    pub(super) fn render(
        &mut self,
        scene: &Scene,
        workspace: Rect,
        dock: Rect,
        command: &str,
        top_offset: u32,
    ) -> Result<RenderedScene, OverlayError> {
        let mut canvas = raster(workspace)?;
        let pos = |p: NormPoint| -> Result<_, OverlayError> {
            let (x, y) = p
                .to_pixel(scene.bounds)
                .map_err(|e| OverlayError::Backend(e.to_string()))?;
            Ok((
                (i64::from(x) - i64::from(workspace.x)) as f32 + 0.5,
                (i64::from(y) - i64::from(workspace.y)) as f32 + 0.5,
            ))
        };
        for shape in &scene.shapes {
            let path = match shape {
                OverlayShape::Circle { center, radius_px } => {
                    let (x, y) = pos(*center)?;
                    if !radius_px.is_finite() || *radius_px <= 0.0 {
                        return Err(OverlayError::Backend(format!("radius_px {radius_px}")));
                    }
                    PathBuilder::from_circle(x, y, *radius_px as f32)
                }
                OverlayShape::Box { bounds } => rounded(
                    Rect {
                        x: bounds.x.saturating_sub(workspace.x),
                        y: bounds.y.saturating_sub(workspace.y),
                        ..*bounds
                    },
                    6.0,
                ),
                OverlayShape::Arrow { from, to } => arrow(pos(*from)?, pos(*to)?),
                OverlayShape::Label { at, text } => {
                    let (x, y) = pos(*at)?;
                    let width =
                        (text.chars().count().min(40) as u32 * 10 + 24).min(workspace.width);
                    let b = Rect {
                        x: (x as i32).min((workspace.width - width) as i32),
                        y: (y as i32).min(workspace.height.saturating_sub(32) as i32),
                        width,
                        height: 32,
                    };
                    if let Some(bg) = rounded(b, 8.0) {
                        fill(&mut canvas, &bg, DARK);
                        outline(&mut canvas, &bg);
                        self.text(
                            &mut canvas,
                            inset(b, 8, 0),
                            text,
                            INK,
                            (14.0, Weight::SEMIBOLD, Align::Center),
                            false,
                        );
                    }
                    continue;
                }
            }
            .ok_or_else(|| OverlayError::Backend("annotation path".into()))?;
            outline(&mut canvas, &path);
        }
        let layout = PillLayout::with_top_offset(scene, dock, top_offset);
        let pill = self.pill(&scene.pill, &layout, command)?;
        Ok(RenderedScene {
            canvas,
            pill,
            layout,
        })
    }

    pub(super) fn pill(
        &mut self,
        state: &PillState,
        layout: &PillLayout,
        command: &str,
    ) -> Result<Pixmap, OverlayError> {
        let mut p = raster(layout.bounds)?;
        let b = Rect {
            x: 0,
            y: 0,
            ..layout.bounds
        };
        if let Some(bg) = rounded(inset(b, 1, 1), 23.0) {
            fill(&mut p, &bg, DARK);
            stroke(&mut p, &bg, RIM, 1.25);
        }
        let orb = match state {
            PillState::Running => Color::rgb(34, 197, 94),
            PillState::Listening | PillState::Editing => ACCENT,
            PillState::Reviewing(_) | PillState::Paused => Color::rgb(229, 154, 43),
            PillState::Ready => Color::rgb(214, 211, 203),
            PillState::Terminated => Color::rgb(113, 117, 126),
        };
        let (cx, cy) = (24.0, layout.orb.y as f32 + 18.0);
        for (radius, color) in [
            (11.0, Color::rgba(orb.r(), orb.g(), orb.b(), 45)),
            (6.0, orb),
        ] {
            fill(
                &mut p,
                &PathBuilder::from_circle(cx, cy, radius).unwrap(),
                color,
            );
        }
        let status = layout.status;
        if let PillState::Reviewing(prompt) = state {
            let row = Rect {
                y: 14,
                height: 22,
                ..status
            };
            let timer = state.countdown(Instant::now()).unwrap();
            self.text(
                &mut p,
                Rect {
                    width: row.width.min(134),
                    ..row
                },
                state.status(),
                INK,
                (14.0, Weight::BOLD, Align::Left),
                false,
            );
            self.text(
                &mut p,
                Rect {
                    x: row.x + 134,
                    width: row.width.saturating_sub(134),
                    ..row
                },
                &timer,
                orb,
                (13.0, Weight::MEDIUM, Align::Left),
                false,
            );
            self.text(
                &mut p,
                Rect { y: 39, ..row },
                &prompt.summary,
                MUTED,
                (14.0, Weight::NORMAL, Align::Left),
                false,
            );
        } else {
            self.text(
                &mut p,
                status,
                state.status(),
                INK,
                (14.0, Weight::SEMIBOLD, Align::Left),
                false,
            );
        }
        if let Some(input) = layout.editor
            && let Some(bg) = rounded(input, 12.0)
        {
            let editing = *state == PillState::Editing;
            fill(&mut p, &bg, Color::rgb(30, 32, 37));
            if editing {
                stroke(&mut p, &bg, ACCENT, 1.5);
            }
            let (text, color) = if command.is_empty() && !editing && input.width < 228 {
                (STATUS_EDITING, MUTED)
            } else if command.is_empty() && !editing {
                (PLACEHOLDER_INPUT, MUTED)
            } else {
                (command, INK)
            };
            let area = inset(input, 11, 0);
            let width = self.text(
                &mut p,
                area,
                text,
                color,
                (13.0, Weight::NORMAL, Align::Left),
                editing,
            );
            if editing && area.width > 0 {
                let x = area.x + width.min(area.width as i32);
                if let Some(cursor) =
                    tiny_skia::Rect::from_xywh(x as f32, area.y as f32 + 8.0, 1.5, 20.0)
                {
                    p.fill_rect(cursor, &paint(ACCENT), Transform::identity(), None);
                }
            }
        }
        for (rect, label, background, foreground) in [
            (layout.stop, BTN_STOP, Color::rgb(200, 30, 30), WHITE),
            (layout.resume, BTN_RESUME, ACCENT, WHITE),
            (layout.confirm, BTN_CONFIRM, INK, Color::rgb(20, 21, 24)),
            (layout.cancel, BTN_CANCEL, Color::rgb(39, 42, 48), INK),
        ] {
            if let Some(rect) = rect
                && let Some(bg) = rounded(rect, 12.0)
            {
                fill(&mut p, &bg, background);
                self.text(
                    &mut p,
                    rect,
                    label,
                    foreground,
                    (14.0, Weight::BOLD, Align::Center),
                    false,
                );
            }
        }
        Ok(p)
    }
}
