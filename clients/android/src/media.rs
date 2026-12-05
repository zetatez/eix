//! Session images for the Android transcript: bytes, limits, cache, decode queue.
//!
//! The phone cannot read the computer's disk, so an attachment arrives over the
//! daemon's authenticated JSON-RPC surface and nothing else. That surface only
//! carries image *references*:
//!
//! * `user_message.payload.images[]` has the shape of
//!   `eix_core::event::ImageAttachment`: `{path, mime, data, blob?, bytes?}`,
//!   where `data` is base64 without a `data:` prefix and `blob` is a
//!   64-hex-digit content id. New prompts set `blob` and leave `data` empty;
//!   older events carry inline `data`.
//! * There is **no authenticated endpoint that returns blob bytes**. The only
//!   image route in `crates/eixd/src/http.rs` is
//!   `GET /share/{share_id}/api/image/{blob}`, which belongs to the guest share
//!   surface and needs the share token, not the client token. So a `blob`-only
//!   attachment cannot be loaded from the phone until the daemon grows an
//!   owner-scoped route (or a `blob.get` RPC). This module reports that as
//!   [`Placeholder::BlobUnavailable`] and exposes [`Loader::with_blob_fetch`] so
//!   the integration can inject the call the day the route exists.
//!
//! What this module deliberately does **not** do: no arbitrary URL fetch, no
//! cross-origin token replay, no local file read, no server-side proxy. Remote
//! URLs and desktop absolute paths become visible placeholders instead, so a
//! transcript never shows a broken image without saying why.
//!
//! Threading: the caller's thread only classifies, hashes once and moves `Arc`s.
//! Base64 decoding, raster decoding and any blob fetch run on one background
//! worker thread fed by a bounded queue, so neither a slow image nor the network
//! can stall a frame. The integration calls [`Loader::prepare`] once per
//! transcript row (that is where the payload is hashed and the job queued),
//! [`Loader::slot`] per frame (harvest plus cache lookup), and [`Loader::poll`]
//! to take the frame's completions in one vector. It creates the GPU texture
//! itself, because that must happen on the render thread.
//!
//! Dependency needs (the integration task owns the manifest): `image` 0.25 with
//! `default-features = false` and the `png` + `jpeg` features. `serde` and
//! `serde_json` are already direct dependencies of this crate; base64 is decoded
//! here, so it needs no crate of its own. Until `mod media;` is added to
//! `src/main.rs` and `image` is declared, the crate build does not compile this
//! module; see the report for what was and was not verified.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

// Explicit paths so this module resolves its children both as a submodule of
// `main.rs` and when compiled directly, which is how the tests run before the
// integration adds `mod media;` to the crate root.
#[path = "media/cache.rs"]
pub mod cache;
#[path = "media/decode.rs"]
pub mod decode;
#[cfg(test)]
#[path = "media/tests.rs"]
mod tests;
#[path = "media/wire.rs"]
pub mod wire;

pub use cache::Cache;
pub use decode::{DecodedImage, Format};
pub use wire::{transcript_images, Attachment, Source};

/// Default ceilings for one image, the decode queue and the resident cache.
///
/// Chosen for a phone, not a desktop. A 12 MiB input covers a full-resolution
/// camera JPEG (~4–8 MiB) with headroom. 24 MP is above any phone camera and
/// stops a compressed-image bomb before it allocates a raster. 2048 px is the
/// edge an Android GPU uploads comfortably. The queue is short on purpose: four
/// jobs against the byte cap bound transient memory at ~48 MiB, while a
/// transcript shows only a handful of images at a time. The cache keeps one
/// screenful plus the images above and below it, under a byte budget a mid-range
/// phone can hold as RGBA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest accepted image payload, before base64 or blob fetch.
    pub max_bytes: usize,
    /// Largest accepted pixel count, checked from the header before decoding.
    pub max_pixels: u64,
    /// Longest edge kept after decode; larger images are downscaled.
    pub max_edge: u32,
    /// Decode/fetch jobs queued at once.
    pub queue: usize,
    /// Resident decoded images.
    pub cache_items: usize,
    /// Resident decoded bytes (RGBA, so 4 bytes per pixel).
    pub cache_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: 12 * 1024 * 1024,
            max_pixels: 24 * 1024 * 1024,
            max_edge: 2048,
            queue: 4,
            cache_items: 24,
            cache_bytes: 128 * 1024 * 1024,
        }
    }
}

/// Why an attachment cannot be drawn. Every variant has a one-line label the UI
/// shows in place of the image; the transcript never hides a skipped image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placeholder {
    /// `http(s)://` reference. Deliberately not fetched on the phone.
    RemoteUrl(String),
    /// A path on the computer. It means nothing on the handheld.
    LocalPath(String),
    /// A content-addressed blob, but no authenticated route fetches it (see the
    /// module docs for the exact gap).
    BlobUnavailable(String),
    /// A reference that is neither inline bytes nor a valid blob id.
    BadReference,
    /// Input larger than `Limits::max_bytes`.
    TooLarge { bytes: u64, limit: u64 },
    /// Dimensions larger than `Limits::max_pixels`.
    TooManyPixels { pixels: u64, limit: u64 },
    /// A format other than PNG/JPEG (GIF, WebP, BMP, AVIF, HEIC, SVG).
    UnsupportedFormat(String),
    /// The payload claimed to be an image but did not decode.
    DecodeFailed,
    /// The injected blob fetcher returned nothing.
    FetchFailed,
    /// The decode queue is saturated; ask again next frame.
    Busy,
}

impl Placeholder {
    /// One line for the UI, short enough for a thumbnail slot.
    pub fn label(&self) -> String {
        match self {
            Self::RemoteUrl(url) => format!("remote image not fetched: {url}"),
            Self::LocalPath(path) => format!("image is on the computer: {path}"),
            Self::BlobUnavailable(blob) => {
                format!("image is stored on the computer (blob {})", short_id(blob))
            }
            Self::BadReference => "unreadable image reference".to_string(),
            Self::TooLarge { bytes, limit } => {
                format!("image too large: {bytes} bytes (limit {limit})")
            }
            Self::TooManyPixels { pixels, limit } => {
                format!("image too large: {pixels} pixels (limit {limit})")
            }
            Self::UnsupportedFormat(format) => format!("unsupported image format: {format}"),
            Self::DecodeFailed => "image could not be decoded".to_string(),
            Self::FetchFailed => "image could not be fetched".to_string(),
            Self::Busy => "image is queued and still loading".to_string(),
        }
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(12).collect()
}

/// Cache identity for one decoded image.
///
/// The session id is part of the key, not decoration: a session switch and a
/// fork can show the same bytes, but a key without the session would let a pixel
/// buffer decoded for the old transcript be served to the new one after a rewind
/// or a fork. `digest` identifies the payload exactly; `label` keeps a blob id
/// and an inline image with equal bytes distinct while debugging.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub session: String,
    pub digest: u64,
    pub label: String,
}

impl Key {
    fn new(session: &str, label: String, bytes: &[u8]) -> Self {
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        Self {
            session: session.to_string(),
            digest: hasher.finish(),
            label,
        }
    }
}

/// One attachment resolved to a stable identity, computed once per transcript
/// row rather than once per frame.
#[derive(Debug, Clone)]
pub struct Prepared {
    key: Option<Key>,
    /// A final placeholder (remote URL, oversize, unsupported format…), or
    /// [`Placeholder::Busy`] when the queue was saturated. `Busy` is
    /// retryable: the caller still holds the attachment and calls
    /// [`Loader::prepare`] again next frame.
    placeholder: Option<Placeholder>,
}

impl Prepared {
    /// The cache key, when the attachment has (or will have) decoded pixels.
    pub fn key(&self) -> Option<&Key> {
        self.key.as_ref()
    }

    /// A placeholder known without any I/O, when the reference cannot load.
    pub fn placeholder(&self) -> Option<&Placeholder> {
        self.placeholder.as_ref()
    }
}

/// What the UI should draw for one attachment this frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Slot {
    /// Pixels ready, from the cache or a finished job.
    Ready(Arc<DecodedImage>),
    /// Queued or decoding; ask again next frame.
    Pending,
    /// Draw this instead of an image.
    Placeholder(Placeholder),
}

/// Fetches blob bytes for `(session id, blob id)`.
///
/// The session is part of the call because the daemon scopes the route to it:
/// a blob must be referenced by that session's own events, which is what keeps
/// one thread's image out of another's reach. Returning `None` surfaces
/// [`Placeholder::FetchFailed`], never a panic.
pub type BlobFetch = Box<dyn Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync>;

enum Job {
    Decode {
        key: Key,
        /// Base64 text from the event, decoded on the worker thread.
        data: String,
        limits: Limits,
    },
    Fetch {
        key: Key,
        /// Session the attachment belongs to; the fetch is scoped to it.
        session: String,
        blob: String,
        fetch: Arc<BlobFetch>,
        limits: Limits,
    },
}

/// Result of one job. `Err` is a placeholder the UI shows instead.
pub type Outcome = Result<Arc<DecodedImage>, Placeholder>;

/// What happened to one job handoff.
enum Offer {
    /// Accepted by the channel or parked for the next drain.
    Accepted,
    /// Neither the channel nor the parked set had room.
    Refused,
    /// The consumer is gone (shutdown).
    Closed,
}

/// One background decode worker plus the shared cache, in-flight set and
/// remembered failures.
///
/// Nothing here blocks and nothing touches the network: [`Self::prepare`] only
/// classifies, hashes and tries to enqueue; [`Self::slot`] only reads state and
/// harvests finished jobs. The queue is bounded (`Limits::queue`), and the
/// parked set is bounded by the same number, so a burst delays an image instead
/// of growing memory; past that the image is a [`Placeholder::Busy`] and the
/// caller asks again next frame.
pub struct Loader {
    limits: Limits,
    fetch: Option<Arc<BlobFetch>>,
    cache: Mutex<Cache>,
    in_flight: Mutex<HashSet<Key>>,
    failed: Mutex<HashMap<Key, Placeholder>>,
    /// Jobs the bounded channel refused, held for the next drain. Bounded by the
    /// channel capacity, so the worst case is `2 * queue` jobs.
    parked: Mutex<Vec<Job>>,
    ready: Arc<Mutex<Vec<(Key, Outcome)>>>,
    tx: Option<SyncSender<Job>>,
    worker: Option<JoinHandle<()>>,
    closed: Arc<AtomicBool>,
}

impl Loader {
    /// Start a loader. Without a fetcher, blob attachments show
    /// [`Placeholder::BlobUnavailable`]; inline attachments still work.
    pub fn new(limits: Limits) -> Self {
        Self::with_blob_fetch(limits, None)
    }

    /// Start a loader that can resolve blob ids through `fetch`.
    pub fn with_blob_fetch(limits: Limits, fetch: Option<BlobFetch>) -> Self {
        let (tx, rx) = sync_channel::<Job>(limits.queue.max(1));
        let ready: Arc<Mutex<Vec<(Key, Outcome)>>> = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let worker_ready = Arc::clone(&ready);
        let worker_closed = Arc::clone(&closed);
        let worker = std::thread::Builder::new()
            .name("eix-media".to_string())
            .spawn(move || run_worker(rx, worker_ready, worker_closed))
            .ok();
        Self {
            limits,
            fetch: fetch.map(Arc::new),
            cache: Mutex::new(Cache::new(limits.cache_items, limits.cache_bytes)),
            in_flight: Mutex::new(HashSet::new()),
            failed: Mutex::new(HashMap::new()),
            parked: Mutex::new(Vec::new()),
            ready,
            tx: Some(tx),
            worker,
            closed,
        }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Classify one attachment and queue its decode exactly once.
    ///
    /// Call this when the transcript row is built, not per frame: it hashes the
    /// payload once, which is the only per-image work on the caller's thread.
    /// A reference that can never load (remote URL, desktop path, blob without a
    /// fetch route, oversized or unsupported input) returns a `Prepared` whose
    /// placeholder is final and performs no I/O.
    pub fn prepare(&self, session: &str, attachment: &Attachment) -> Prepared {
        let source = match attachment.source(self.limits) {
            Ok(source) => source,
            Err(placeholder) => {
                return Prepared {
                    key: None,
                    placeholder: Some(placeholder),
                }
            }
        };
        let (key, job) = match source {
            Source::Inline(data) => {
                let key = Key::new(
                    session,
                    format!("inline:{}", attachment.mime),
                    data.as_bytes(),
                );
                let job = Job::Decode {
                    key: key.clone(),
                    data,
                    limits: self.limits,
                };
                (key, job)
            }
            Source::Blob(blob) => {
                let Some(fetch) = self.fetch.clone() else {
                    return Prepared {
                        key: None,
                        placeholder: Some(Placeholder::BlobUnavailable(blob)),
                    };
                };
                let key = Key::new(session, format!("blob:{blob}"), blob.as_bytes());
                let job = Job::Fetch {
                    key: key.clone(),
                    session: session.to_string(),
                    blob,
                    fetch,
                    limits: self.limits,
                };
                (key, job)
            }
            Source::RemoteUrl(url) => {
                return Prepared {
                    key: None,
                    placeholder: Some(Placeholder::RemoteUrl(url)),
                }
            }
            Source::LocalPath(path) => {
                return Prepared {
                    key: None,
                    placeholder: Some(Placeholder::LocalPath(path)),
                }
            }
            Source::Empty => {
                return Prepared {
                    key: None,
                    placeholder: Some(Placeholder::BadReference),
                }
            }
        };
        // Already known: decoded or failed before. One job per key.
        if self.is_cached(&key) || self.is_failed(&key) {
            return Prepared {
                key: Some(key),
                placeholder: None,
            };
        }
        let Ok(mut in_flight) = self.in_flight.lock() else {
            return Prepared {
                key: None,
                placeholder: Some(Placeholder::DecodeFailed),
            };
        };
        if !in_flight.insert(key.clone()) {
            // Already queued or decoding.
            return Prepared {
                key: Some(key),
                placeholder: None,
            };
        }
        drop(in_flight);
        match self.offer(job) {
            Offer::Accepted => Prepared {
                key: Some(key),
                placeholder: None,
            },
            Offer::Refused => {
                self.forget_in_flight(&key);
                Prepared {
                    key: Some(key),
                    placeholder: Some(Placeholder::Busy),
                }
            }
            Offer::Closed => {
                self.forget_in_flight(&key);
                Prepared {
                    key: None,
                    placeholder: Some(Placeholder::DecodeFailed),
                }
            }
        }
    }

    /// Per-frame lookup for a [`Prepared`] attachment.
    ///
    /// Harvests finished jobs first, so a caller that draws only through this
    /// method still makes progress; [`Self::poll`] is the batch form.
    pub fn slot(&self, prepared: &Prepared) -> Slot {
        self.drain_parked();
        let _ = self.harvest();
        if let Some(placeholder) = &prepared.placeholder {
            // Including `Busy`: this method never re-enqueues, so it cannot
            // allocate or hash. The caller retries a `Busy` row by preparing
            // it again, which is the only call that queues work.
            return Slot::Placeholder(placeholder.clone());
        }
        let Some(key) = prepared.key.as_ref() else {
            return Slot::Placeholder(Placeholder::BadReference);
        };
        if let Some(slot) = self.resolve(key) {
            return slot;
        }
        if let Ok(in_flight) = self.in_flight.lock() {
            if in_flight.contains(key) {
                return Slot::Pending;
            }
        }
        // Not cached, not failed, not in flight: the job was dropped on shutdown.
        Slot::Placeholder(Placeholder::DecodeFailed)
    }

    /// One-shot convenience for callers without a place to keep a [`Prepared`].
    /// It hashes the payload on every call, so a draw loop should use
    /// [`Self::prepare`] once and [`Self::slot`] per frame.
    pub fn request(&self, session: &str, attachment: &Attachment) -> Slot {
        self.slot(&self.prepare(session, attachment))
    }

    /// Take every job that finished since the last call. Create the GPU texture
    /// for each `Ok` value on the render thread; the pixels are also in the
    /// cache, so [`Self::slot`] returns them either way.
    pub fn poll(&self) -> Vec<(Key, Outcome)> {
        self.drain_parked();
        self.harvest()
    }

    /// Number of payloads queued, parked or decoding.
    pub fn in_flight_len(&self) -> usize {
        self.in_flight
            .lock()
            .map(|in_flight| in_flight.len())
            .unwrap_or(0)
    }

    /// Drop every cached image that does not belong to `session`.
    ///
    /// Call on a session switch. Keys already carry the session, so this is a
    /// memory reclaim rather than a correctness gate; both layers are cheap.
    pub fn retain_session(&self, session: &str) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.retain_session(session);
        }
        if let Ok(mut failed) = self.failed.lock() {
            failed.retain(|key, _| key.session == session);
        }
    }

    /// Drop all cached pixels and remembered failures (fork, rewind, or a retry
    /// after a transient fetch error).
    pub fn clear(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
        if let Ok(mut failed) = self.failed.lock() {
            failed.clear();
        }
    }

    /// Send a job, park it, or report that it does not fit.
    fn offer(&self, job: Job) -> Offer {
        let Some(tx) = self.tx.as_ref() else {
            return Offer::Closed;
        };
        match tx.try_send(job) {
            Ok(()) => Offer::Accepted,
            Err(TrySendError::Full(job)) => {
                // Bounded parking: at most one queue's worth, so a burst delays
                // an image instead of growing the backlog without limit.
                let Ok(mut parked) = self.parked.lock() else {
                    return Offer::Refused;
                };
                if parked.len() < self.limits.queue.max(1) {
                    parked.push(job);
                    Offer::Accepted
                } else {
                    Offer::Refused
                }
            }
            Err(TrySendError::Disconnected(_)) => Offer::Closed,
        }
    }

    /// Cache hit or remembered failure for one key.
    fn resolve(&self, key: &Key) -> Option<Slot> {
        if let Ok(mut cache) = self.cache.lock() {
            if let Some(hit) = cache.get(key) {
                return Some(Slot::Ready(hit));
            }
        }
        if let Ok(failed) = self.failed.lock() {
            if let Some(placeholder) = failed.get(key) {
                return Some(Slot::Placeholder(placeholder.clone()));
            }
        }
        None
    }

    /// Move finished jobs into the cache and the failure map.
    fn harvest(&self) -> Vec<(Key, Outcome)> {
        let mut ready = match self.ready.lock() {
            Ok(mut ready) => std::mem::take(&mut *ready),
            Err(_) => return Vec::new(),
        };
        if ready.is_empty() {
            return ready;
        }
        if let Ok(mut in_flight) = self.in_flight.lock() {
            for (key, _) in &ready {
                in_flight.remove(key);
            }
        }
        if let (Ok(mut cache), Ok(mut failed)) = (self.cache.lock(), self.failed.lock()) {
            for (key, outcome) in &ready {
                match outcome {
                    Ok(image) => cache.insert(key.clone(), Arc::clone(image)),
                    Err(placeholder) => {
                        failed.insert(key.clone(), placeholder.clone());
                    }
                }
            }
        }
        ready.shrink_to_fit();
        ready
    }

    fn is_failed(&self, key: &Key) -> bool {
        self.failed
            .lock()
            .map(|failed| failed.contains_key(key))
            .unwrap_or(false)
    }

    fn is_cached(&self, key: &Key) -> bool {
        self.cache
            .lock()
            .map(|mut cache| cache.get(key).is_some())
            .unwrap_or(false)
    }

    fn forget_in_flight(&self, key: &Key) {
        if let Ok(mut in_flight) = self.in_flight.lock() {
            in_flight.remove(key);
        }
    }

    /// Move parked jobs into the channel while it has room. A job that still
    /// does not fit stays parked, so the caller is never blocked.
    fn drain_parked(&self) {
        let (Some(tx), Ok(mut parked)) = (self.tx.as_ref(), self.parked.lock()) else {
            return;
        };
        while let Some(job) = parked.pop() {
            match tx.try_send(job) {
                Ok(()) => {}
                Err(TrySendError::Full(job)) => {
                    parked.push(job);
                    break;
                }
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        // Dropping the sender closes the channel and ends `rx.recv()`.
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_worker(rx: Receiver<Job>, ready: Arc<Mutex<Vec<(Key, Outcome)>>>, closed: Arc<AtomicBool>) {
    while let Ok(job) = rx.recv() {
        if closed.load(Ordering::Acquire) {
            break;
        }
        let (key, outcome) = match job {
            Job::Decode { key, data, limits } => {
                let outcome = match wire::decode_inline(&data) {
                    Ok(bytes) => decode::decode(&bytes, limits),
                    Err(placeholder) => Err(placeholder),
                };
                (key, outcome)
            }
            Job::Fetch {
                key,
                session,
                blob,
                fetch,
                limits,
            } => {
                let outcome = match fetch(&session, &blob) {
                    Some(bytes) => decode::decode(&bytes, limits),
                    None => Err(Placeholder::FetchFailed),
                };
                (key, outcome)
            }
        };
        if let Ok(mut ready) = ready.lock() {
            ready.push((key, outcome));
        }
    }
}

/// Scale `natural` down to fit inside `max`, preserving aspect ratio and never
/// upscaling. Logical points in, logical points out.
pub fn fit(natural: (u32, u32), max: (f32, f32)) -> (f32, f32) {
    let (width, height) = (natural.0 as f32, natural.1 as f32);
    if width <= 0.0 || height <= 0.0 {
        return (0.0, 0.0);
    }
    let scale = (max.0 / width).min(max.1 / height).min(1.0);
    (width * scale, height * scale)
}
