//! The user's own animated GIF for the menu bar: what is accepted, the copy
//! Muelle keeps, and its frames composed as a GIF viewer shows them. Settings
//! states these rules; both it and the dock apply them here.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

use windows::{
    Win32::{
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
            IWICMetadataQueryReader, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
            WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize, StructuredStorage::PROPVARIANT,
            },
            Variant::{VT_UI1, VT_UI2},
        },
        UI::Shell::SHCreateMemStream,
    },
    core::{HSTRING, PCWSTR},
};

use crate::icons::IconImage;

/// The largest file accepted.
pub const MAX_BYTES: u64 = 16 * 1024 * 1024;
/// The most frames kept; a longer animation stops at the last of them.
pub const MAX_FRAMES: u32 = 200;
/// The largest canvas accepted, in pixels.
const MAX_PIXELS: u64 = 1024 * 1024;
/// What a frame without a usable delay waits, as browsers do: GIFs that say
/// 0 or 10 ms mean "as fast as possible", which would burn the processor.
const DEFAULT_DELAY_MS: u32 = 100;
const MIN_DELAY_MS: u32 = 20;

/// Why a file cannot be the menu bar's GIF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Not a GIF, or one that cannot be read.
    Format,
    /// The file is larger than `MAX_BYTES`, or its canvas too large.
    TooLarge,
    /// The copy could not be written.
    Save,
}

impl Problem {
    /// The name Settings knows it by.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Format => "format",
            Self::TooLarge => "size",
            Self::Save => "save",
        }
    }
}

/// One picture of the animation and how long it stays, in milliseconds.
pub struct Frame {
    pub image: IconImage,
    pub delay_ms: u32,
}

/// The file's bytes, if it is a GIF of an acceptable size.
fn read_bytes(path: &Path) -> Result<Vec<u8>, Problem> {
    let length = fs::metadata(path).map_err(|_| Problem::Format)?.len();
    if length > MAX_BYTES {
        return Err(Problem::TooLarge);
    }
    let bytes = fs::read(path).map_err(|_| Problem::Format)?;
    if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Err(Problem::Format);
    }
    Ok(bytes)
}

/// The animation in `path`, each frame `height` pixels tall and at most
/// `max_width` wide, keeping its proportions.
pub fn load(path: &Path, height: u32, max_width: u32) -> Result<Vec<Frame>, Problem> {
    let bytes = read_bytes(path)?;
    // SAFETY: Balanced below, once every COM object is released.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let frames = decode(&bytes, height.max(1), max_width.max(1));
    if com.is_ok() {
        // SAFETY: Balances the successful initialization above.
        unsafe { CoUninitialize() };
    }
    frames
}

/// A number from a GIF's metadata, such as "/imgdesc/Left".
fn number(reader: &IWICMetadataQueryReader, name: &str) -> Option<u32> {
    let name = HSTRING::from(name);
    let mut value = PROPVARIANT::default();
    // SAFETY: `value` receives a plain number here (VT_UI1 or VT_UI2), which
    // owns nothing, so it needs no PropVariantClear.
    unsafe {
        reader
            .GetMetadataByName(PCWSTR(name.as_ptr()), &raw mut value)
            .ok()?;
        let inner = &value.Anonymous.Anonymous;
        match inner.vt {
            VT_UI2 => Some(u32::from(inner.Anonymous.uiVal)),
            VT_UI1 => Some(u32::from(inner.Anonymous.bVal)),
            _ => None,
        }
    }
}

/// The size `width` by `height` takes at `target` pixels tall, at most
/// `max_width` wide.
fn fitted(width: u32, height: u32, target: u32, max_width: u32) -> (u32, u32) {
    let (w, h) = (f64::from(width), f64::from(height));
    let mut out = (f64::from(target) * w / h, f64::from(target));
    if out.0 > f64::from(max_width) {
        out = (f64::from(max_width), f64::from(max_width) * h / w);
    }
    ((out.0.round() as u32).max(1), (out.1.round() as u32).max(1))
}

/// Draws `frame` (premultiplied BGRA, `fw` by `fh`) over `canvas` at `left`,
/// `top`, as a GIF frame lands on what the earlier ones left.
fn compose(canvas: &mut [u8], canvas_width: u32, canvas_height: u32, frame: &[u8], at: [u32; 4]) {
    let [left, top, fw, fh] = at;
    for y in 0..fh {
        let cy = top + y;
        if cy >= canvas_height {
            break;
        }
        for x in 0..fw {
            let cx = left + x;
            if cx >= canvas_width {
                break;
            }
            let s = ((y * fw + x) * 4) as usize;
            let d = ((cy * canvas_width + cx) * 4) as usize;
            let alpha = u32::from(frame[s + 3]);
            if alpha == 255 {
                canvas[d..d + 4].copy_from_slice(&frame[s..s + 4]);
            } else if alpha > 0 {
                for channel in 0..4 {
                    let under = u32::from(canvas[d + channel]) * (255 - alpha) / 255;
                    canvas[d + channel] = (u32::from(frame[s + channel]) + under).min(255) as u8;
                }
            }
        }
    }
}

fn decode(bytes: &[u8], height: u32, max_width: u32) -> Result<Vec<Frame>, Problem> {
    // SAFETY: Input bytes and all WIC objects remain alive until each
    // CopyPixels completes; every destination is sized for its exact stride.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|_| Problem::Format)?;
        let stream = SHCreateMemStream(Some(bytes)).ok_or(Problem::Format)?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .map_err(|_| Problem::Format)?;
        let count = decoder.GetFrameCount().map_err(|_| Problem::Format)?;
        if count == 0 {
            return Err(Problem::Format);
        }
        let first = decoder.GetFrame(0).map_err(|_| Problem::Format)?;
        let (mut first_width, mut first_height) = (0, 0);
        first
            .GetSize(&mut first_width, &mut first_height)
            .map_err(|_| Problem::Format)?;
        // The logical screen every frame is drawn on.
        let screen = decoder.GetMetadataQueryReader().ok();
        let canvas_width = screen
            .as_ref()
            .and_then(|reader| number(reader, "/logscrdesc/Width"))
            .filter(|width| *width > 0)
            .unwrap_or(first_width);
        let canvas_height = screen
            .as_ref()
            .and_then(|reader| number(reader, "/logscrdesc/Height"))
            .filter(|height| *height > 0)
            .unwrap_or(first_height);
        if canvas_width == 0 || canvas_height == 0 {
            return Err(Problem::Format);
        }
        if u64::from(canvas_width) * u64::from(canvas_height) > MAX_PIXELS {
            return Err(Problem::TooLarge);
        }
        let (out_width, out_height) = fitted(canvas_width, canvas_height, height, max_width);
        let mut canvas = vec![0u8; (canvas_width * canvas_height * 4) as usize];
        let mut frames = Vec::with_capacity(count.min(MAX_FRAMES) as usize);
        for index in 0..count.min(MAX_FRAMES) {
            let frame = decoder.GetFrame(index).map_err(|_| Problem::Format)?;
            let reader = frame.GetMetadataQueryReader().ok();
            let read = |name| reader.as_ref().and_then(|reader| number(reader, name));
            let left = read("/imgdesc/Left").unwrap_or(0);
            let top = read("/imgdesc/Top").unwrap_or(0);
            let delay_ms = read("/grctlext/Delay")
                .map(|hundredths| hundredths * 10)
                .filter(|ms| *ms >= MIN_DELAY_MS)
                .unwrap_or(DEFAULT_DELAY_MS);
            let disposal = read("/grctlext/Disposal").unwrap_or(0);
            let (mut fw, mut fh) = (0, 0);
            frame
                .GetSize(&mut fw, &mut fh)
                .map_err(|_| Problem::Format)?;
            if u64::from(fw) * u64::from(fh) > MAX_PIXELS {
                return Err(Problem::TooLarge);
            }
            let converter = factory
                .CreateFormatConverter()
                .map_err(|_| Problem::Format)?;
            converter
                .Initialize(
                    &frame,
                    &GUID_WICPixelFormat32bppPBGRA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .map_err(|_| Problem::Format)?;
            let mut pixels = vec![0u8; (fw * fh * 4) as usize];
            converter
                .CopyPixels(std::ptr::null(), fw * 4, &mut pixels)
                .map_err(|_| Problem::Format)?;
            // "Restore to previous" puts back what was there before this frame.
            let previous = (disposal == 3).then(|| canvas.clone());
            compose(
                &mut canvas,
                canvas_width,
                canvas_height,
                &pixels,
                [left, top, fw, fh],
            );
            let composed = factory
                .CreateBitmapFromMemory(
                    canvas_width,
                    canvas_height,
                    &GUID_WICPixelFormat32bppPBGRA,
                    canvas_width * 4,
                    &canvas,
                )
                .map_err(|_| Problem::Format)?;
            let scaler = factory.CreateBitmapScaler().map_err(|_| Problem::Format)?;
            scaler
                .Initialize(
                    &composed,
                    out_width,
                    out_height,
                    WICBitmapInterpolationModeFant,
                )
                .map_err(|_| Problem::Format)?;
            let mut bgra = vec![0u8; (out_width * out_height * 4) as usize];
            scaler
                .CopyPixels(std::ptr::null(), out_width * 4, &mut bgra)
                .map_err(|_| Problem::Format)?;
            frames.push(Frame {
                image: IconImage {
                    width: out_width,
                    height: out_height,
                    bgra,
                },
                delay_ms,
            });
            match disposal {
                // "Restore to background": the frame's area becomes clear.
                2 => {
                    for y in top..(top + fh).min(canvas_height) {
                        for x in left..(left + fw).min(canvas_width) {
                            let d = ((y * canvas_width + x) * 4) as usize;
                            canvas[d..d + 4].fill(0);
                        }
                    }
                }
                3 => {
                    if let Some(previous) = previous {
                        canvas = previous;
                    }
                }
                _ => {}
            }
        }
        Ok(frames)
    }
}

fn folder() -> PathBuf {
    PathBuf::from(env::var_os("APPDATA").unwrap_or_default())
        .join("Muelle")
        .join("menu-gifs")
}

/// Checks `source` and keeps a copy, so that moving or deleting the original
/// changes nothing. Returns the copy's path. Older copies go, except
/// `current`, which the settings still name until the new one is saved.
pub fn import(source: &Path, current: Option<&Path>) -> Result<PathBuf, Problem> {
    import_into(&folder(), source, current)
}

fn import_into(folder: &Path, source: &Path, current: Option<&Path>) -> Result<PathBuf, Problem> {
    let bytes = read_bytes(source)?;
    // Decoding a small copy proves the dock will be able to show it.
    load(source, 16, 64)?;
    // Named by content (FNV-1a), so another GIF is always another path,
    // which is how the dock notices it.
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let copy = folder.join(format!("gif-{hash:016x}.gif"));
    fs::create_dir_all(folder).map_err(|_| Problem::Save)?;
    fs::write(&copy, bytes).map_err(|_| Problem::Save)?;
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        let ours = entry.file_name().to_string_lossy().starts_with("gif-");
        if ours && path != copy && Some(path.as_path()) != current {
            // A copy left behind costs only its space.
            let _ = fs::remove_file(path);
        }
    }
    Ok(copy)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A 2×2 GIF of two frames: red, then blue, 0.5 s each.
    const TWO_FRAMES: &[u8] = &[
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x02, 0x00, 0x02, 0x00, 0xF0, 0x00, 0x00, 0xFF, 0x00,
        0x00, 0x00, 0x00, 0xFF, 0x21, 0xF9, 0x04, 0x00, 0x32, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00,
        0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x02, 0x02, 0x84, 0x51, 0x00, 0x21, 0xF9, 0x04,
        0x00, 0x32, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00,
        0x02, 0x02, 0x8C, 0x53, 0x00, 0x3B,
    ];

    fn scratch(name: &str) -> PathBuf {
        let folder = env::temp_dir().join(format!("muelle-gif-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn sizes_keep_their_proportions_within_the_widest_allowed() {
        assert_eq!(fitted(100, 50, 20, 60), (40, 20));
        assert_eq!(fitted(400, 50, 20, 60), (60, 8));
        assert_eq!(fitted(10, 10, 22, 60), (22, 22));
    }

    #[test]
    fn a_frame_lands_over_what_the_earlier_ones_left() {
        let mut canvas = vec![10u8; 2 * 2 * 4];
        // A clear pixel keeps what is under it; an opaque one replaces it.
        let frame = [0, 0, 0, 0, 200, 100, 50, 255];
        compose(&mut canvas, 2, 2, &frame, [0, 1, 2, 1]);
        assert_eq!(&canvas[8..12], &[10, 10, 10, 10]);
        assert_eq!(&canvas[12..16], &[200, 100, 50, 255]);
        assert_eq!(&canvas[..8], &[10; 8]);
    }

    #[test]
    fn only_gifs_are_accepted_and_their_frames_keep_their_delays() {
        let folder = scratch("rules");
        let file = folder.join("picked.gif");
        fs::write(&file, TWO_FRAMES).unwrap();
        let frames = load(&file, 4, 64).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].image.width, frames[0].image.height), (4, 4));
        assert!(frames.iter().all(|frame| frame.delay_ms == 500));
        // Red first, blue second (BGRA).
        assert_eq!(&frames[0].image.bgra[..4], &[0, 0, 255, 255]);
        assert_eq!(&frames[1].image.bgra[..4], &[255, 0, 0, 255]);
        fs::write(&file, b"\x89PNG not a gif").unwrap();
        assert_eq!(load(&file, 4, 64).err(), Some(Problem::Format));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_kept_copy_outlives_the_original() {
        let root = scratch("copies");
        let (kept, source) = (root.join("kept"), root.join("source.gif"));
        fs::write(&source, TWO_FRAMES).unwrap();
        let copy = import_into(&kept, &source, None).unwrap();
        assert_eq!(copy.extension().unwrap(), "gif");
        fs::remove_file(&source).unwrap();
        assert_eq!(load(&copy, 8, 64).unwrap().len(), 2);
        fs::remove_dir_all(root).unwrap();
    }
}
