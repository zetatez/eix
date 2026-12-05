//! Format sniffing, size gates and raster decoding.
//!
//! Only PNG and JPEG are accepted. The sniff happens on the magic bytes before
//! the decoder is handed anything, so a GIF/WebP/HEIC file becomes an explicit
//! [`Placeholder::UnsupportedFormat`] instead of a generic decode failure. The
//! dimension gate runs on the header via `into_dimensions`, before pixel
//! allocation, which is what stops a 60000×60000 PNG header from taking the app
//! down.

use super::{Limits, Placeholder};
use std::sync::Arc;

/// Raster format this module can draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
        }
    }

    /// Magic-byte sniff. Nothing else is trusted, including the `mime` field:
    /// a mislabelled attachment must not reach a decoder for another format.
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Some(Self::Png);
        }
        if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            return Some(Self::Jpeg);
        }
        None
    }
}

/// Decoded pixels, RGBA8, downscaled to [`Limits::max_edge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// Size after downscaling; this is what the UI uploads.
    pub width: u32,
    pub height: u32,
    /// Size in the file, kept so the UI can show "downscaled from …".
    pub natural: (u32, u32),
    /// `width * height * 4` bytes, row-major.
    pub rgba: Vec<u8>,
}

impl DecodedImage {
    /// Bytes this image occupies in the cache.
    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }
}

/// Sniff, gate and decode one payload.
pub fn decode(bytes: &[u8], limits: Limits) -> Result<Arc<DecodedImage>, Placeholder> {
    if bytes.len() > limits.max_bytes {
        return Err(Placeholder::TooLarge {
            bytes: bytes.len() as u64,
            limit: limits.max_bytes as u64,
        });
    }
    let format =
        Format::sniff(bytes).ok_or_else(|| Placeholder::UnsupportedFormat(sniffed(bytes)))?;
    let (natural_width, natural_height) = dimensions(bytes, format, limits)?;
    let pixels = u64::from(natural_width) * u64::from(natural_height);
    if pixels > limits.max_pixels {
        return Err(Placeholder::TooManyPixels {
            pixels,
            limit: limits.max_pixels,
        });
    }
    let decoded = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| Placeholder::DecodeFailed)?
        .decode()
        .map_err(|_| Placeholder::DecodeFailed)?;
    let (width, height) = (decoded.width(), decoded.height());
    let decoded = if width > limits.max_edge || height > limits.max_edge {
        let scale = limits.max_edge as f32 / width.max(height) as f32;
        let target_width = ((width as f32 * scale).round() as u32).max(1);
        let target_height = ((height as f32 * scale).round() as u32).max(1);
        decoded.resize(
            target_width,
            target_height,
            image::imageops::FilterType::Triangle,
        )
    } else {
        decoded
    };
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err(Placeholder::DecodeFailed);
    }
    Ok(Arc::new(DecodedImage {
        width,
        height,
        natural: (natural_width, natural_height),
        rgba: rgba.into_raw(),
    }))
}

/// Header dimensions only. Runs before the full decode, so the pixel cap can
/// reject a decompression bomb without allocating its raster.
fn dimensions(bytes: &[u8], format: Format, limits: Limits) -> Result<(u32, u32), Placeholder> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| Placeholder::DecodeFailed)?;
    if reader.format().is_none() {
        return Err(Placeholder::UnsupportedFormat(format.as_str().to_string()));
    }
    // A header that claims a size far past the cap is refused before any
    // pixel buffer exists; the loop below keeps the error honest for a wrong
    // header that still parses.
    match reader.into_dimensions() {
        Ok((width, height)) => Ok((width, height)),
        Err(_) => Err(if bytes.len() > limits.max_bytes {
            Placeholder::TooLarge {
                bytes: bytes.len() as u64,
                limit: limits.max_bytes as u64,
            }
        } else {
            Placeholder::DecodeFailed
        }),
    }
}

/// Name the format we rejected, for the placeholder text. Signature-only, so it
/// never depends on a decoder for a format this module does not support.
fn sniffed(bytes: &[u8]) -> String {
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "gif".to_string();
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(&b"WEBP"[..]) {
        return "webp".to_string();
    }
    if bytes.starts_with(b"BM") {
        return "bmp".to_string();
    }
    if bytes.get(4..8) == Some(&b"ftyp"[..]) {
        // Compare the ftyp brand as a slice: a byte-string pattern cannot match
        // `Option<&[u8]>` directly.
        let brand = bytes.get(8..12).unwrap_or_default();
        return match brand {
            b"avif" | b"avis" => "avif".to_string(),
            b"heic" | b"heix" | b"mif1" | b"msf1" => "heic".to_string(),
            _ => "unknown".to_string(),
        };
    }
    if bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml") {
        return "svg".to_string();
    }
    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits::default()
    }

    #[test]
    fn the_sniff_is_magic_byte_only() {
        assert_eq!(Format::sniff(b"\x89PNG\r\n\x1a\nrest"), Some(Format::Png));
        assert_eq!(Format::sniff(&[0xFF, 0xD8, 0xFF, 0x00]), Some(Format::Jpeg));
        assert_eq!(Format::sniff(b"GIF89a..."), None);
        assert_eq!(Format::sniff(b"<svg></svg>"), None);
        assert_eq!(sniffed(b"GIF89a..."), "gif");
        assert_eq!(sniffed(b"RIFF\x00\x00\x00\x00WEBP"), "webp");
        assert_eq!(sniffed(b"BM...."), "bmp");
    }

    #[test]
    fn a_non_image_and_a_truncated_header_fail_without_panicking() {
        assert_eq!(
            decode(b"<html>not an image</html>", limits()).unwrap_err(),
            Placeholder::UnsupportedFormat("unknown".to_string())
        );
        // Right magic bytes, no IHDR: a decode failure, not a crash.
        assert_eq!(
            decode(b"\x89PNG\r\n\x1a\n", limits()).unwrap_err(),
            Placeholder::DecodeFailed
        );
    }

    #[test]
    fn the_byte_cap_is_checked_before_the_reader() {
        let small = Limits {
            max_bytes: 4,
            ..limits()
        };
        assert_eq!(
            decode(b"\x89PNG\r\n\x1a\n", small).unwrap_err(),
            Placeholder::TooLarge { bytes: 8, limit: 4 }
        );
    }
}
