//! Copying photos to the system clipboard as actual image data (PNG / DIB)
//! rather than file paths, and reading copied file lists on Windows.

use gpui_kit::App;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use std::io::Cursor;
use std::path::{Path, PathBuf};

/// An image ready to put on the clipboard, upright per its EXIF orientation.
pub struct PreparedImage {
    pub png: Vec<u8>,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub width: u32,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub height: u32,
    /// Top-down RGBA pixels, used to build a Windows CF_DIB payload.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub rgba: Vec<u8>,
}

/// Decodes `path` off the UI thread, applies EXIF orientation so rotated phone
/// photos paste upright, and encodes PNG bytes.
pub fn prepare_image(path: &Path) -> anyhow::Result<PreparedImage> {
    let bytes = std::fs::read(path)?;
    let mut decoder = ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation().ok();
    let mut image = DynamicImage::from_decoder(decoder)?;
    if let Some(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    let mut png = Vec::new();
    image.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(PreparedImage {
        png,
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

/// Puts `image` on the system clipboard as image data (not a file path).
pub fn write_image(image: PreparedImage, cx: &mut App) {
    #[cfg(windows)]
    {
        let _ = cx;
        if let Err(e) = write_image_windows(&image) {
            tracing::warn!("writing image to Windows clipboard: {e}");
        }
    }
    #[cfg(not(windows))]
    {
        let gpui_image =
            gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, image.png);
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(&gpui_image));
    }
}

/// Builds a bottom-up 32-bit BGRA Windows DIB (`BITMAPINFOHEADER` + pixels)
/// for `CF_DIB`.
#[cfg_attr(not(windows), allow(dead_code))]
fn dib_bytes(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    const HEADER_SIZE: usize = 40;
    let row_bytes = (width as usize) * 4;
    let pixel_bytes = row_bytes * (height as usize);
    let mut out = Vec::with_capacity(HEADER_SIZE + pixel_bytes);
    // BITMAPINFOHEADER (little-endian, 40 bytes).
    out.extend_from_slice(&(HEADER_SIZE as u32).to_le_bytes()); // biSize
    out.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    for y in (0..height as usize).rev() {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in row.as_chunks::<4>().0 {
            out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    out
}

#[cfg(windows)]
fn write_image_windows(image: &PreparedImage) -> windows::core::Result<()> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::core::w;

    const CF_DIB: u32 = 8;

    unsafe fn set_bytes(format: u32, data: &[u8]) -> windows::core::Result<()> {
        let mem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len())? };
        let ptr = unsafe { GlobalLock(mem) };
        if ptr.is_null() {
            let _ = unsafe { GlobalFree(Some(mem)) };
            return Err(windows::core::Error::from_thread());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
            let _ = GlobalUnlock(mem);
        }
        if unsafe { SetClipboardData(format, Some(HANDLE(mem.0))) }.is_err() {
            let _ = unsafe { GlobalFree(Some(mem)) };
            return Err(windows::core::Error::from_thread());
        }
        Ok(())
    }

    let dib = dib_bytes(image.width, image.height, &image.rgba);
    unsafe {
        OpenClipboard(None)?;
    }
    let result = (|| -> windows::core::Result<()> {
        unsafe {
            EmptyClipboard()?;
            let png_fmt = RegisterClipboardFormatW(w!("PNG"));
            if png_fmt != 0 {
                let _ = set_bytes(png_fmt, &image.png);
            }
            set_bytes(CF_DIB, &dib)?;
        }
        Ok(())
    })();
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

/// Files on the Windows clipboard (`CF_HDROP`, e.g. copied in Explorer).
#[cfg(windows)]
pub fn pasted_files() -> Vec<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    const CF_HDROP: u32 = 15;
    let mut paths = Vec::new();
    unsafe {
        if OpenClipboard(None).is_err() {
            return paths;
        }
        if let Ok(handle) = GetClipboardData(CF_HDROP) {
            let hdrop = HDROP(handle.0);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, None);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; (len as usize) + 1];
                let written = DragQueryFileW(hdrop, i, Some(&mut buf));
                if written > 0 {
                    buf.truncate(written as usize);
                    paths.push(PathBuf::from(OsString::from_wide(&buf)));
                }
            }
        }
        let _ = CloseClipboard();
    }
    paths
}

#[cfg(not(windows))]
pub fn pasted_files() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_png_and_bottom_up_bgra_dib() {
        let dir = std::env::temp_dir().join(format!("bb-clip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.jpg");
        let mut img = image::RgbImage::new(2, 2);
        // Top-left red, bottom-right blue.
        img.put_pixel(0, 0, image::Rgb([255, 0, 0]));
        img.put_pixel(1, 0, image::Rgb([0, 255, 0]));
        img.put_pixel(0, 1, image::Rgb([0, 0, 255]));
        img.put_pixel(1, 1, image::Rgb([255, 255, 255]));
        img.save(&path).unwrap();

        let prepared = prepare_image(&path).unwrap();
        assert!(prepared.png.starts_with(b"\x89PNG"));
        assert_eq!((prepared.width, prepared.height), (2, 2));

        let dib = dib_bytes(2, 2, &[
            255, 0, 0, 255, 0, 255, 0, 255, // top row
            0, 0, 255, 255, 10, 20, 30, 255, // bottom row
        ]);
        assert_eq!(dib.len(), 40 + 16);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        // Bottom row comes first in BGRA: (0,0,255,255) -> [255,0,0,255].
        assert_eq!(&dib[40..44], &[255, 0, 0, 255]);
        // Top-left red comes in second row: (255,0,0,255) -> [0,0,255,255].
        assert_eq!(&dib[48..52], &[0, 0, 255, 255]);

        std::fs::remove_dir_all(dir).ok();
    }
}
