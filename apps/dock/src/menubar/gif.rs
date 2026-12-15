//! The user's animated GIF beside Task View: its frames drawn once into
//! surfaces, and a timer that swaps the one the brush shows, so playing it
//! never redraws the bar. It plays only while the bar is on screen; each
//! display's copy of the bar plays its own.

use anyhow::{Context, Result, anyhow};
use windows::{
    UI::Composition::{CompositionDrawingSurface, CompositionSurfaceBrush},
    Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer},
};

use crate::gfx::{Gfx, LabelBrush};

use super::{GIF_TIMER, MenuBar};

/// How tall the GIF stands in the bar, and the most it may spread, in DIPs:
/// the bar's full height, edge to edge.
const HEIGHT: f32 = super::HEIGHT;
const MAX_WIDTH: f32 = 84.0;
/// The radius of its rounded corners, in DIPs.
const RADIUS: f32 = 4.0;

pub(super) struct Gif {
    file: String,
    /// The scale its frames were decoded for.
    scale: f32,
    surfaces: Vec<CompositionDrawingSurface>,
    /// How long each frame stays, in milliseconds.
    delays: Vec<u32>,
    brush: CompositionSurfaceBrush,
    width: f32,
    height: f32,
    frame: usize,
    playing: bool,
}

fn load(gfx: &Gfx, file: &str, scale: f32) -> Result<Gif> {
    let mut frames = muelle_shell::menu_gif::load(
        std::path::Path::new(file),
        (HEIGHT * scale).round() as u32,
        (MAX_WIDTH * scale).round() as u32,
    )
    .map_err(|problem| anyhow!("{problem:?}"))?;
    for frame in &mut frames {
        let image = &mut frame.image;
        round_corners(&mut image.bgra, image.width, image.height, RADIUS * scale);
    }
    let first = frames.first().context("GIF sin fotogramas")?;
    let (width, height) = (first.image.width as f32, first.image.height as f32);
    let surfaces = frames
        .iter()
        .map(|frame| gfx.image_surface(&frame.image))
        .collect::<Result<Vec<_>>>()?;
    let brush = gfx.compositor.CreateSurfaceBrushWithSurface(&surfaces[0])?;
    Ok(Gif {
        file: file.to_owned(),
        scale,
        delays: frames.iter().map(|frame| frame.delay_ms).collect(),
        surfaces,
        brush,
        width,
        height,
        frame: 0,
        playing: false,
    })
}

/// Rounds the corners of a frame of premultiplied BGRA pixels to `radius`
/// pixels, softening the edge so it does not look jagged.
fn round_corners(bgra: &mut [u8], width: u32, height: u32, radius: f32) {
    let (w, h) = (width as f32, height as f32);
    let radius = radius.min(w / 2.0).min(h / 2.0);
    if radius < 1.0 {
        return;
    }
    for (index, pixel) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (index as u32 % width) as f32 + 0.5;
        let y = (index as u32 / width) as f32 + 0.5;
        // How far the pixel lies past the corner's circle, if in a corner.
        let dx = (radius - x).max(x - (w - radius)).max(0.0);
        let dy = (radius - y).max(y - (h - radius)).max(0.0);
        if dx == 0.0 || dy == 0.0 {
            continue;
        }
        let coverage = (radius - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
        for value in pixel {
            *value = (f32::from(*value) * coverage).round() as u8;
        }
    }
}

impl MenuBar {
    /// Shows `file`, Muelle's copy of the user's GIF, or nothing.
    pub fn set_gif(&mut self, gfx: &Gfx, file: Option<&str>) -> Result<()> {
        for mirror in &mut self.mirrors {
            mirror.set_gif(gfx, file)?;
        }
        if self.gif_file.as_deref() == file {
            return Ok(());
        }
        self.stop_gif();
        self.gif = None;
        self.gif_file = file.map(str::to_owned);
        self.refresh(gfx)
    }

    /// The GIF's brush at `scale`, decoded the first time and again after a
    /// change of scale. One that cannot be read is logged and dropped until
    /// the settings name a GIF again.
    pub(super) fn gif_brush(&mut self, gfx: &Gfx, scale: f32) -> Option<LabelBrush> {
        let file = self.gif_file.clone()?;
        let stale = self
            .gif
            .as_ref()
            .is_none_or(|gif| gif.scale != scale || gif.file != file);
        if stale {
            self.stop_gif();
            self.gif = match load(gfx, &file, scale) {
                Ok(gif) => Some(gif),
                Err(error) => {
                    muelle_shell::log::line(&format!("GIF de la barra: {error:#}"));
                    self.gif_file = None;
                    None
                }
            };
            let shown = self.visible && !(self.auto_hide && !self.revealed);
            self.sync_gif(shown);
        }
        let gif = self.gif.as_ref()?;
        Some(LabelBrush {
            brush: gif.brush.clone(),
            width: gif.width,
            height: gif.height,
        })
    }

    /// Plays the GIF while the bar is `shown`; hidden, it rests on its frame.
    pub(super) fn sync_gif(&mut self, shown: bool) {
        let Some(gif) = &mut self.gif else {
            return;
        };
        let wanted = shown && gif.surfaces.len() > 1;
        if wanted == gif.playing {
            return;
        }
        gif.playing = wanted;
        // SAFETY: A timer on our own window.
        unsafe {
            if wanted {
                SetTimer(Some(self.hwnd), GIF_TIMER, gif.delays[gif.frame], None);
            } else {
                let _ = KillTimer(Some(self.hwnd), GIF_TIMER);
            }
        }
    }

    fn stop_gif(&mut self) {
        self.sync_gif(false);
    }

    /// The next frame, then a wait as long as it asks.
    pub fn gif_tick(&mut self) -> Result<()> {
        let Some(gif) = &mut self.gif else {
            return Ok(());
        };
        if !gif.playing {
            return Ok(());
        }
        gif.frame = (gif.frame + 1) % gif.surfaces.len();
        gif.brush.SetSurface(&gif.surfaces[gif.frame])?;
        // SAFETY: A timer on our own window; this replaces the running one.
        unsafe {
            SetTimer(Some(self.hwnd), GIF_TIMER, gif.delays[gif.frame], None);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::round_corners;

    #[test]
    fn corners_turn_clear_and_the_rest_stays() {
        let (width, height) = (20u32, 10u32);
        let mut bgra = vec![255u8; (width * height * 4) as usize];
        round_corners(&mut bgra, width, height, 4.0);
        let alpha = |x: u32, y: u32| bgra[((y * width + x) * 4 + 3) as usize];
        for (x, y) in [
            (0, 0),
            (width - 1, 0),
            (0, height - 1),
            (width - 1, height - 1),
        ] {
            assert_eq!(alpha(x, y), 0, "corner {x},{y}");
        }
        assert_eq!(alpha(10, 0), 255, "top edge");
        assert_eq!(alpha(0, 5), 255, "left edge");
        assert_eq!(alpha(10, 5), 255, "middle");
        // The arc is softened, neither clear nor solid.
        assert!((1..255).contains(&alpha(1, 1)), "arc {}", alpha(1, 1));
    }
}
