//! Image attachments: resolve bytes, decode, and cache GPU textures.
//!
//! Images reach the desktop through three routes: inline base64 (older
//! events), a content-addressed blob under `<data>/blobs`, or a local path
//! (composer attachments and provider files). All three funnel through the
//! same texture cache, keyed by their source identity.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use egui::{ColorImage, Context, TextureHandle, TextureId, TextureOptions, Vec2};
use eix_core::ImageAttachment;

/// Longest edge uploaded to the GPU. Bigger inputs are downscaled once and
/// the cached texture is reused at every zoom level.
const MAX_EDGE: u32 = 2048;

#[derive(Clone)]
pub struct LoadedImage {
    pub id: TextureId,
    /// Natural size in logical points.
    pub size: Vec2,
}

struct Entry {
    texture: TextureHandle,
    size: Vec2,
}

fn cache() -> &'static Mutex<HashMap<String, Option<Entry>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Entry>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Load an event attachment. Returns `None` for remote URLs or missing bytes;
/// callers show a compact placeholder in that case.
pub fn attachment(ctx: &Context, data_dir: &Path, image: &ImageAttachment) -> Option<LoadedImage> {
    let (key, bytes) = resolve(data_dir, image)?;
    load(ctx, &key, bytes)
}

/// Load a local file path, used for composer thumbnails and figures.
///
/// The cache key carries the modification time: models overwrite the same
/// figure path when they redraw one, and a path-only key would keep showing
/// the previous PNG until the window restarts.
pub fn file(ctx: &Context, path: &Path) -> Option<LoadedImage> {
    let modified = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|delta| delta.as_millis())
        .unwrap_or(0);
    let key = format!("path:{}:{modified}", path.display());
    let bytes = std::fs::read(path).ok()?;
    load(ctx, &key, bytes)
}

fn resolve(data_dir: &Path, image: &ImageAttachment) -> Option<(String, Vec<u8>)> {
    if !image.data.is_empty() {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(image.data.as_bytes())
            .ok()?;
        // Hash the payload so two different inline images never share a slot.
        return Some((format!("data:{}", hash(&bytes)), bytes));
    }
    if let Some(blob) = image.blob.as_deref().filter(|blob| blob.len() >= 2) {
        let path: PathBuf = data_dir.join("blobs").join(&blob[..2]).join(blob);
        let bytes = std::fs::read(path).ok()?;
        return Some((format!("blob:{blob}"), bytes));
    }
    if image.path.starts_with("http://") || image.path.starts_with("https://") {
        return None;
    }
    let path = PathBuf::from(&image.path);
    let bytes = std::fs::read(&path).ok()?;
    let modified = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|delta| delta.as_millis())
        .unwrap_or(0);
    Some((format!("file:{}:{modified}", path.display()), bytes))
}

fn load(ctx: &Context, key: &str, bytes: Vec<u8>) -> Option<LoadedImage> {
    if let Ok(cache) = cache().lock() {
        if let Some(hit) = cache.get(key) {
            return hit.as_ref().map(|entry| LoadedImage {
                id: entry.texture.id(),
                size: entry.size,
            });
        }
    }

    let entry = decode(ctx, key, bytes);
    let result = entry.as_ref().map(|entry| LoadedImage {
        id: entry.texture.id(),
        size: entry.size,
    });
    if let Ok(mut cache) = cache().lock() {
        cache.insert(key.to_string(), entry);
    }
    result
}

fn decode(ctx: &Context, key: &str, bytes: Vec<u8>) -> Option<Entry> {
    let decoded = image::load_from_memory(&bytes).ok()?;
    let ppp = ctx.pixels_per_point().clamp(1.0, 4.0);
    let longest = decoded.width().max(decoded.height());
    let limit = (MAX_EDGE as f32 * ppp) as u32;
    let decoded = if longest > limit {
        let scale = limit as f32 / longest as f32;
        let width = ((decoded.width() as f32 * scale).round() as u32).max(1);
        let height = ((decoded.height() as f32 * scale).round() as u32).max(1);
        decoded.resize(width, height, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let pixels = rgba.into_raw();
    let color = ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &pixels);
    let texture = ctx.load_texture(
        format!("eix-image-{width}x{height}-{}", hash(bytes.as_slice())),
        color,
        TextureOptions::LINEAR,
    );
    let _ = key;
    Some(Entry {
        texture,
        size: Vec2::new(width as f32 / ppp, height as f32 / ppp),
    })
}

/// Scale `size` down to fit inside `max`, preserving aspect ratio. Never
/// upscales, so small icons stay crisp instead of turning blocky.
pub fn fit(size: Vec2, max_width: f32, max_height: f32) -> Vec2 {
    let scale = (max_width / size.x).min(max_height / size.y).min(1.0);
    Vec2::new(size.x * scale, size.y * scale)
}

fn hash(bytes: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}
