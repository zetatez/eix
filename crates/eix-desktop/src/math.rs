//! Rasterized LaTeX math.
//!
//! egui has no math layout of its own, so we lean on `latex-rust`: it parses
//! and lays out TeX on exact rationals, then emits a transparent PNG. We upload
//! that as a texture and cache it by source, style, colour and pixel density.
//! Failed parses return `None` and the caller falls back to the compact Unicode
//! approximation in [`crate::md::math_text`], so an exotic construct never
//! turns into a blank spot.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use egui::{Color32, ColorImage, Context, TextureHandle, TextureId, TextureOptions, Vec2};
use latex_rust::{Dim, MathFont, PngBackground, PngOptions};

#[derive(Clone)]
pub struct MathImage {
    pub id: TextureId,
    /// Size in logical points, already divided by the pixel density used to
    /// rasterize it.
    pub size: Vec2,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    source: String,
    display: bool,
    color: [u8; 3],
    /// Font size and pixel density, rounded so tiny sub-pixel changes do not
    /// thrash the cache.
    size_milli: u32,
    dpi_milli: u32,
}

struct Entry {
    texture: TextureHandle,
    size: Vec2,
}

fn cache() -> &'static Mutex<HashMap<Key, Option<Entry>>> {
    static CACHE: OnceLock<Mutex<HashMap<Key, Option<Entry>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

thread_local! {
    // `MathFont` holds parsed face data; loading it once per UI thread is
    // enough and keeps every formula from re-reading the embedded font.
    static FONT: RefCell<Option<MathFont>> = const { RefCell::new(None) };
}

/// Render `latex` and return a cached GPU texture plus its logical size.
pub fn render(
    ctx: &Context,
    latex: &str,
    display: bool,
    color: Color32,
    font_px: f32,
) -> Option<MathImage> {
    let source = latex.trim();
    if source.is_empty() {
        return None;
    }
    let ppp = ctx.pixels_per_point().clamp(1.0, 4.0);
    let key = Key {
        source: source.to_string(),
        display,
        color: [color.r(), color.g(), color.b()],
        size_milli: (font_px * 1000.0).round() as u32,
        dpi_milli: (72.0 * ppp * 1000.0).round() as u32,
    };

    if let Ok(cache) = cache().lock() {
        if let Some(hit) = cache.get(&key) {
            return hit.as_ref().map(|entry| MathImage {
                id: entry.texture.id(),
                size: entry.size,
            });
        }
    }

    let entry = rasterize(ctx, source, display, color, font_px, ppp);
    let result = entry.as_ref().map(|entry| MathImage {
        id: entry.texture.id(),
        size: entry.size,
    });
    if let Ok(mut cache) = cache().lock() {
        cache.insert(key, entry);
    }
    result
}

fn rasterize(
    ctx: &Context,
    source: &str,
    display: bool,
    color: Color32,
    font_px: f32,
    ppp: f32,
) -> Option<Entry> {
    let bytes = FONT.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = MathFont::stix_two_math().ok();
        }
        let font = slot.as_ref()?;
        let options = PngOptions {
            font_size_pt: Dim::ratio((font_px * 100.0).round() as i64, 100),
            dpi: Dim::ratio((72.0 * ppp * 100.0).round() as i64, 100),
            color: latex_rust::Color::rgb(color.r(), color.g(), color.b()),
            background: PngBackground::Transparent,
            display,
        };
        latex_rust::latex_to_png(source, font, &options).ok()
    })?;

    let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).ok()?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let pixels = rgba.into_raw();
    let image = ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &pixels);
    let texture = ctx.load_texture(
        format!("eix-math-{width}x{height}-{}", source.len()),
        image,
        TextureOptions::LINEAR,
    );
    let size = Vec2::new(width as f32 / ppp, height as f32 / ppp);
    Some(Entry { texture, size })
}

#[cfg(test)]
mod tests {
    use super::render;
    use egui::{Color32, Context};

    #[test]
    fn real_world_formulas_rasterize() {
        let ctx = Context::default();
        let samples = [
            r"\zeta(s)=\sum_{n\ge1}n^{-s}=\prod_p(1-p^{-s})^{-1}",
            r"\frac{\pi s}{2}",
            r"\sqrt{x^2+y^2}",
            r"\mathbb{C}",
            r"\mathrm{Re}(s)=\tfrac12",
            r"\Gamma(1-s)\,\zeta(1-s)",
            r"\underbrace{1+2+\cdots+n}_{n(n+1)/2}",
            r"\boxed{x^2}",
            r"\mathcal{W}",
            r"\begin{aligned} a&=b\\ c&=d\end{aligned}",
            r"\int_0^\infty e^{-x^2}\,dx=\frac{\sqrt{\pi}}{2}",
        ];
        for sample in samples {
            let image = render(&ctx, sample, false, Color32::BLACK, 15.0);
            assert!(image.is_some(), "failed to rasterize {sample}");
            let image = image.unwrap();
            assert!(image.size.x > 1.0 && image.size.y > 1.0, "{sample}");
        }
    }
}
