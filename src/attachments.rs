//! In-memory image encoding for attachments: JPEG or PNG, resolution-capped,
//! never written to temporary files.

use std::io::Cursor;
use std::path::Path;

use base64::Engine as _;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, RgbaImage};

use crate::chat::ImageAttachment;
use crate::config::ScreenshotFormat;

/// Scale down so the longest edge is at most `max_edge`; then encode as JPEG/PNG
/// and base64-wrap the bytes into an `ImageAttachment`.
pub fn encode_image(
    image: &RgbaImage,
    format: ScreenshotFormat,
    jpeg_quality: u8,
    max_edge: u32,
    label: Option<String>,
) -> Result<ImageAttachment, String> {
    if image.width() == 0 || image.height() == 0 {
        return Err("image has zero size".into());
    }
    let mut dynimg = DynamicImage::ImageRgba8(image.clone());
    let longest = image.width().max(image.height());
    if max_edge >= 64 && longest > max_edge {
        let scale = max_edge as f32 / longest as f32;
        let nw = ((image.width() as f32 * scale).round() as u32).max(1);
        let nh = ((image.height() as f32 * scale).round() as u32).max(1);
        // CatmullRom keeps small text sharper than Triangle/bilinear when a
        // full monitor or large window is scaled down to max_edge.
        dynimg = dynimg.resize_exact(nw, nh, FilterType::CatmullRom);
    }
    let (w, h) = (dynimg.width(), dynimg.height());
    let (mime, bytes) = match format {
        ScreenshotFormat::Jpeg => {
            let rgb = dynimg.to_rgb8();
            let quality = jpeg_quality.clamp(1, 100);
            let mut buf = Vec::new();
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
            enc.encode_image(&rgb)
                .map_err(|e| format!("JPEG encode failed: {e}"))?;
            ("image/jpeg".to_string(), buf)
        }
        ScreenshotFormat::Png => {
            let mut buf = Vec::new();
            let mut cursor = Cursor::new(&mut buf);
            dynimg
                .write_to(&mut cursor, ImageFormat::Png)
                .map_err(|e| format!("PNG encode failed: {e}"))?;
            ("image/png".to_string(), buf)
        }
    };
    Ok(ImageAttachment {
        mime,
        data_b64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        width: w,
        height: h,
        label,
    })
}

/// Read an image file (PNG or JPEG) and turn it into an attachment.
pub fn encode_file(
    path: &Path,
    format: ScreenshotFormat,
    jpeg_quality: u8,
    max_edge: u32,
    label: Option<String>,
) -> Result<ImageAttachment, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if bytes.len() > 40 * 1024 * 1024 {
        return Err(format!("{} is too large to attach (limit 40 MB)", path.display()));
    }
    let dynimg = image::load_from_memory(&bytes)
        .map_err(|e| format!("{} is not a PNG or JPEG image ({e})", path.display()))?;
    let rgba = dynimg.to_rgba8();
    encode_image(&rgba, format, jpeg_quality, max_edge, label)
}

/// Decode the base64 payload back into an RGBA image (used for previews).
pub fn decode_to_rgba(att: &ImageAttachment) -> Option<RgbaImage> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(att.data_b64.as_bytes())
        .ok()?;
    image::load_from_memory(&bytes).ok().map(|d| d.to_rgba8())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn sample(w: u32, h: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
        }
        img
    }

    #[test]
    fn encodes_jpeg_with_cap() {
        let img = sample(600, 300);
        let att = encode_image(&img, ScreenshotFormat::Jpeg, 70, 300, Some("test".into())).unwrap();
        assert_eq!(att.mime, "image/jpeg");
        assert_eq!((att.width, att.height), (300, 150));
        assert_eq!(att.label.as_deref(), Some("test"));
        assert!(att.data_b64.len() > 100);
        assert!(decode_to_rgba(&att).is_some());
    }

    #[test]
    fn encodes_png_without_upscale() {
        let img = sample(64, 48);
        let att = encode_image(&img, ScreenshotFormat::Png, 80, 1600, None).unwrap();
        assert_eq!(att.mime, "image/png");
        assert_eq!((att.width, att.height), (64, 48));
        assert!(att.data_b64.starts_with("iVBOR"));
    }

    #[test]
    fn rejects_empty_image() {
        let img = RgbaImage::new(0, 0);
        assert!(encode_image(&img, ScreenshotFormat::Jpeg, 80, 800, None).is_err());
    }
}
