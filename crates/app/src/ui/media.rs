//! Photos and videos in the transcript: decoded and scaled down off the
//! UI thread, once per file, so a chat full of 12-megapixel photos holds
//! small textures. A video shows its first frame. The scaled-down copy is
//! kept beside the file, so opening the chat again reads that instead of
//! the full photo. The full file stays on disk for opening.

use gpui_kit::RenderImage;
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageFormat, ImageReader};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

/// Longest side of a decoded thumbnail, in pixels: two device pixels per
/// point of the largest bubble.
pub const THUMB_MAX: u32 = 640;
/// Frames kept from an animated GIF.
const GIF_FRAMES: usize = 300;

/// The largest a photo is drawn inline, in points.
pub const MAX_W: f32 = 260.;
pub const MAX_H: f32 = 300.;
const MIN_SIDE: f32 = 60.;

/// The size a photo is drawn at: its own aspect ratio within the bubble
/// limits, or a 4:3 placeholder while its size is unknown.
pub fn display_size(width: Option<i64>, height: Option<i64>) -> (f32, f32) {
    let (w, h) = match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w as f32, h as f32),
        _ => (4., 3.),
    };
    let scale = (MAX_W / w).min(MAX_H / h);
    ((w * scale).max(MIN_SIDE), (h * scale).max(MIN_SIDE))
}

/// Decodes raw image bytes (e.g. a Find My map screenshot) into a texture-ready
/// image no larger than [`THUMB_MAX`].
pub fn from_bytes(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    decode(bytes).map(render)
}

/// Decodes `path` into a texture-ready image no larger than [`THUMB_MAX`],
/// upright per its EXIF orientation. GIFs keep their animation.
pub fn thumbnail(path: &Path) -> Option<Arc<RenderImage>> {
    if let Some(image) = read_cached(path) {
        return Some(render(image));
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.starts_with(b"GIF8")
        && let Some(frames) = gif_frames(&bytes)
    {
        return Some(Arc::new(RenderImage::new(frames)));
    }
    let image = decode(&bytes)?;
    save_cached(&image, path);
    Some(render(image))
}

/// The photo in `bytes`, upright and no larger than [`THUMB_MAX`].
fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok();
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    if image.width() > THUMB_MAX || image.height() > THUMB_MAX {
        image = image.thumbnail(THUMB_MAX, THUMB_MAX);
    }
    Some(image)
}

fn render(image: DynamicImage) -> Arc<RenderImage> {
    let mut rgba = image.to_rgba8();
    to_bgra(&mut rgba);
    Arc::new(RenderImage::new([Frame::new(rgba)]))
}

/// Where the scaled-down copy of `path` is kept: beside it, as
/// `<name>.thumb`.
fn cached(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".thumb");
    path.with_file_name(name)
}

fn read_cached(path: &Path) -> Option<DynamicImage> {
    let bytes = std::fs::read(cached(path)).ok()?;
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()
}

/// Keeps `image` as `path`'s scaled-down copy: a JPEG, or a PNG where it
/// has transparency. Best effort; without it the next open decodes the
/// file again.
fn save_cached(image: &DynamicImage, path: &Path) {
    let to = cached(path);
    let mut part = to.clone().into_os_string();
    part.push(".part");
    let part = PathBuf::from(part);
    let saved = if image.color().has_alpha() {
        image.save_with_format(&part, ImageFormat::Png)
    } else {
        DynamicImage::ImageRgb8(image.to_rgb8()).save_with_format(&part, ImageFormat::Jpeg)
    };
    if saved.is_err() || std::fs::rename(&part, &to).is_err() {
        std::fs::remove_file(&part).ok();
    }
}

/// The first frame of a video, upright and no larger than
/// [`THUMB_MAX`], from `ffmpeg` (the .deb recommends it). `None` without
/// it, so the video shows as a file card.
pub fn video_frame(path: &Path) -> Option<Arc<RenderImage>> {
    if let Some(image) = read_cached(path) {
        return Some(render(image));
    }
    let fit = format!(
        "scale='min({THUMB_MAX},iw)':'min({THUMB_MAX},ih)':force_original_aspect_ratio=decrease"
    );
    let out = crate::process::command("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &fit,
            "-f",
            "image2pipe",
            "-c:v",
            "png",
            "-",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let image = image::load_from_memory(&out.stdout).ok()?;
    save_cached(&image, path);
    Some(render(image))
}

fn gif_frames(bytes: &[u8]) -> Option<Vec<Frame>> {
    let decoder = GifDecoder::new(Cursor::new(bytes)).ok()?;
    let mut frames = Vec::new();
    for frame in decoder.into_frames().take(GIF_FRAMES) {
        let frame = frame.ok()?;
        let (left, top, delay) = (frame.left(), frame.top(), frame.delay());
        let mut buffer = frame.into_buffer();
        to_bgra(&mut buffer);
        frames.push(Frame::from_parts(buffer, left, top, delay));
    }
    (!frames.is_empty()).then_some(frames)
}

/// GPUI's textures are BGRA.
fn to_bgra(image: &mut image::RgbaImage) {
    for pixel in image.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
}

/// "1.2 MB", "340 KB".
pub fn file_size(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} KB", b / 1e3)
    } else {
        format!("{bytes} bytes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_photos_in_the_bubble() {
        assert_eq!(display_size(Some(4032), Some(3024)), (260., 195.));
        assert_eq!(display_size(Some(3024), Some(4032)), (225., 300.));
        assert_eq!(display_size(None, None), (260., 195.));
        // A tall strip keeps a usable width.
        assert_eq!(display_size(Some(10), Some(1000)).0, MIN_SIDE);
    }

    #[test]
    fn scales_down_and_swaps_channels() {
        let dir = std::env::temp_dir().join(format!("bb-thumb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.png");
        let mut big = image::RgbaImage::new(1600, 800);
        big.pixels_mut()
            .for_each(|p| *p = image::Rgba([255, 0, 0, 255]));
        big.save(&path).unwrap();
        let thumb = thumbnail(&path).unwrap();
        let size = thumb.size(0);
        assert_eq!((size.width.0, size.height.0), (640, 320));
        // Red in RGBA is blue-first in BGRA.
        assert_eq!(&thumb.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
        // The scaled-down copy is kept, a PNG since the photo has an alpha
        // channel, and read next time instead of the photo.
        let copy = cached(&path);
        assert!(std::fs::read(&copy).unwrap().starts_with(b"\x89PNG"));
        std::fs::write(&path, b"no longer a photo").unwrap();
        let again = thumbnail(&path).unwrap();
        assert_eq!(again.size(0), size);
        assert_eq!(&again.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
        // An opaque photo's copy is a JPEG.
        let opaque = dir.join("opaque.png");
        image::RgbImage::new(800, 800).save(&opaque).unwrap();
        thumbnail(&opaque).unwrap();
        assert!(
            std::fs::read(cached(&opaque))
                .unwrap()
                .starts_with(&[0xff, 0xd8])
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_video_shows_its_first_frame() {
        let dir = std::env::temp_dir().join(format!("bb-video-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mov");
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=1280x720:d=1",
            ])
            .args(["-c:v", "mjpeg"])
            .arg(&path)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let frame = video_frame(&path).unwrap();
        assert!(cached(&path).exists());
        std::fs::remove_file(cached(&path)).unwrap();
        let size = frame.size(0);
        assert_eq!((size.width.0, size.height.0), (640, 360));
        let bgra = frame.as_bytes(0).unwrap();
        assert!(bgra[2] > 200 && bgra[0] < 60, "{:?}", &bgra[..4]);
        // Not a video: no frame, so it falls back to a card.
        std::fs::write(&path, b"not a video").unwrap();
        assert!(video_frame(&path).is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn sizes() {
        assert_eq!(file_size(512), "512 bytes");
        assert_eq!(file_size(340_000), "340 KB");
        assert_eq!(file_size(1_250_000), "1.2 MB");
    }
}
