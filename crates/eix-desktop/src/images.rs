//! Image attachments: resolve bytes, decode, and cache GPU textures.
//!
//! Images reach the desktop through three routes: inline base64 (older
//! events), a content-addressed blob under `<data>/blobs`, or a local path
//! (composer attachments and provider files). All three funnel through the
//! same texture cache, keyed by their source identity.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use egui::{ColorImage, Context, TextureHandle, TextureId, TextureOptions, Vec2};
use eix_core::ImageAttachment;

/// Longest edge uploaded to the GPU. Bigger inputs are downscaled once and
/// the cached texture is reused at every zoom level.
const MAX_EDGE: u32 = 2048;

/// Textures kept resident. A transcript shows a few figures at a time and the
/// composer a handful of thumbnails, so one screenful plus the open viewer fits
/// comfortably; anything past this scrolls out of view and can be decoded again
/// on the way back. Without a bound, every image ever attached stayed on the
/// GPU for the life of the window.
const CACHE_CAPACITY: usize = 24;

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

/// Small key-ordered LRU. A hit moves its key to the back, an insert past
/// capacity evicts the front. Hand-written because the workspace has no LRU
/// crate; dropping an evicted `TextureHandle` is what frees the GPU memory.
struct Lru<V> {
    order: VecDeque<String>,
    map: HashMap<String, V>,
    capacity: usize,
}

impl<V> Lru<V> {
    fn new(capacity: usize) -> Self {
        Self {
            order: VecDeque::new(),
            map: HashMap::new(),
            capacity,
        }
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        if !self.map.contains_key(key) {
            return None;
        }
        if let Some(position) = self.order.iter().position(|seen| seen == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.to_string());
        self.map.get_mut(key)
    }

    /// Insert `value`, returning the evicted key when the cache was full.
    fn insert(&mut self, key: String, value: V) -> Option<String> {
        let mut evicted = None;
        if !self.map.contains_key(&key) {
            if self.map.len() >= self.capacity {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                    evicted = Some(oldest);
                }
            }
            self.order.push_back(key.clone());
        }
        self.map.insert(key, value);
        evicted
    }
}

fn cache() -> &'static Mutex<Lru<Option<Entry>>> {
    static CACHE: OnceLock<Mutex<Lru<Option<Entry>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Lru::new(CACHE_CAPACITY)))
}

/// Load an event attachment. Returns `None` for remote URLs or missing bytes;
/// callers show a compact placeholder in that case.
///
/// The cache is consulted before the payload is decoded from base64 or read
/// from disk: figures are requested on every frame, and the hot path should be
/// a key lookup, not a file read.
pub fn attachment(ctx: &Context, data_dir: &Path, image: &ImageAttachment) -> Option<LoadedImage> {
    let key = attachment_key(image)?;
    load_cached(ctx, &key, || attachment_bytes(data_dir, image))
}

/// Load a local file path, used for composer thumbnails and figures.
///
/// The cache key carries the modification time: models overwrite the same
/// figure path when they redraw one, and a path-only key would keep showing
/// the previous PNG until the window restarts.
pub fn file(ctx: &Context, path: &Path) -> Option<LoadedImage> {
    let modified = modified_millis(path);
    let key = path_key(path, modified);
    load_cached(ctx, &key, || std::fs::read(path).ok())
}

/// Cache identity for a file figure. The mtime keeps an overwritten path from
/// serving the previous PNG until the window restarts.
fn path_key(path: &Path, modified: u128) -> String {
    format!("path:{}:{modified}", path.display())
}

fn modified_millis(path: &Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|delta| delta.as_millis())
        .unwrap_or(0)
}

fn attachment_key(image: &ImageAttachment) -> Option<String> {
    if !image.data.is_empty() {
        // Hash the payload so two different inline images never share a slot.
        return Some(format!("data:{}", hash(image.data.as_bytes())));
    }
    if let Some(blob) = image.blob.as_deref().filter(|blob| blob.len() >= 2) {
        return Some(format!("blob:{blob}"));
    }
    if image.path.starts_with("http://") || image.path.starts_with("https://") {
        return None;
    }
    let path = PathBuf::from(&image.path);
    let modified = modified_millis(&path);
    Some(format!("file:{}:{modified}", path.display()))
}

fn attachment_bytes(data_dir: &Path, image: &ImageAttachment) -> Option<Vec<u8>> {
    if !image.data.is_empty() {
        return base64::engine::general_purpose::STANDARD
            .decode(image.data.as_bytes())
            .ok();
    }
    if let Some(blob) = image.blob.as_deref().filter(|blob| blob.len() >= 2) {
        let path: PathBuf = data_dir.join("blobs").join(&blob[..2]).join(blob);
        return std::fs::read(path).ok();
    }
    std::fs::read(PathBuf::from(&image.path)).ok()
}

fn loaded(entry: &Entry) -> LoadedImage {
    LoadedImage {
        id: entry.texture.id(),
        size: entry.size,
    }
}

fn load_cached(
    ctx: &Context,
    key: &str,
    bytes: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<LoadedImage> {
    if let Ok(mut cache) = cache().lock() {
        if let Some(hit) = cache.get_mut(key) {
            return hit.as_ref().map(loaded);
        }
    }

    let bytes = bytes()?;
    let entry = decode(ctx, key, bytes);
    let result = entry.as_ref().map(loaded);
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

#[cfg(test)]
mod tests {
    use super::{load_cached, path_key, Lru, CACHE_CAPACITY};
    use std::path::Path;

    /// Past capacity the oldest key goes, so the texture map cannot grow with
    /// every image a session ever showed.
    #[test]
    fn an_insert_past_capacity_evicts_the_oldest_key() {
        let mut lru: Lru<u8> = Lru::new(3);
        assert_eq!(lru.insert("a".into(), 1), None);
        assert_eq!(lru.insert("b".into(), 2), None);
        assert_eq!(lru.insert("c".into(), 3), None);
        assert_eq!(lru.insert("d".into(), 4), Some("a".to_string()));
        assert_eq!(lru.map.len(), 3);
        assert!(!lru.map.contains_key("a"));
        assert_eq!(lru.map.get("d"), Some(&4));
    }

    /// A hit refreshes recency, so a key read this frame is not the next one
    /// evicted.
    #[test]
    fn a_hit_moves_the_key_to_the_back() {
        let mut lru: Lru<u8> = Lru::new(2);
        lru.insert("a".into(), 1);
        lru.insert("b".into(), 2);
        assert_eq!(lru.get_mut("a").copied(), Some(1));
        assert_eq!(lru.insert("c".into(), 3), Some("b".to_string()));
        assert!(lru.map.contains_key("a"));
    }

    #[test]
    fn the_default_capacity_is_bounded() {
        assert_eq!(CACHE_CAPACITY, 24);
        let mut lru: Lru<u8> = Lru::new(CACHE_CAPACITY);
        for index in 0..CACHE_CAPACITY + 5 {
            lru.insert(format!("k{index}"), 0);
        }
        assert_eq!(lru.map.len(), CACHE_CAPACITY);
        assert!(
            !lru.map.contains_key("k0"),
            "the first five entries are gone"
        );
        assert!(lru.map.contains_key("k23"));
    }

    /// A cached entry (even a failed decode) must be served without touching
    /// the source again: the transcript asks for the same figure every frame.
    #[test]
    fn a_cached_entry_is_served_without_reading_again() {
        let ctx = egui::Context::default();
        let reads = std::cell::Cell::new(0);
        let key = "test:lazy-read";
        let first = load_cached(&ctx, key, || {
            reads.set(reads.get() + 1);
            Some(b"not an image".to_vec())
        });
        assert!(first.is_none());
        let second = load_cached(&ctx, key, || {
            reads.set(reads.get() + 1);
            Some(b"not an image".to_vec())
        });
        assert!(second.is_none());
        assert_eq!(reads.get(), 1, "the second lookup read the source again");
    }

    /// Rewriting a figure in place must decode again rather than serve the
    /// previous PNG.
    #[test]
    fn a_new_mtime_changes_the_cache_key() {
        let path = Path::new("/tmp/figure.png");
        assert_ne!(path_key(path, 1_000), path_key(path, 2_000));
        assert_eq!(path_key(path, 1_000), "path:/tmp/figure.png:1000");
    }
}

#[cfg(test)]
mod fit_tests {
    use super::fit;
    use egui::vec2;

    #[test]
    fn fit_only_shrinks_and_keeps_aspect() {
        let size = fit(vec2(1000.0, 500.0), 400.0, 800.0);
        assert!((size.x - 400.0).abs() < 1e-4);
        assert!((size.y - 200.0).abs() < 1e-4);
    }

    #[test]
    fn fit_never_upscales_a_small_image() {
        assert_eq!(fit(vec2(100.0, 50.0), 400.0, 400.0), vec2(100.0, 50.0));
    }

    #[test]
    fn fit_honours_the_height_cap() {
        let size = fit(vec2(100.0, 1000.0), 400.0, 200.0);
        assert!((size.y - 200.0).abs() < 1e-4);
        assert!((size.x - 20.0).abs() < 1e-4);
    }
}
