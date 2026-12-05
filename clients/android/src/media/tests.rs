//! Behavioural tests for the media module.
//!
//! The fixtures are real encoder output, not hand-written headers: the PNG is
//! 3×2 RGB with six distinct pixels, the JPEG is 4×3 flat RGB (12,34,56). Two
//! bytes on disk must therefore decode to exact dimensions and (for PNG) exact
//! pixels, and a JPEG's lossy result is checked within a small tolerance.

use super::*;
use std::time::{Duration, Instant};

/// 3×2 PNG. Row 0: (255,0,0) (0,255,0) (0,0,255); row 1: (255,255,0)
/// (10,20,30) (200,100,50).
const PNG_3X2: &str = "iVBORw0KGgoAAAANSUhEUgAAAAMAAAACCAIAAAASFvFNAAAAHElEQVR4nGP4z8DA8J+BgeE/4///DNyicvsCRABB8QZdRox9gAAAAABJRU5ErkJggg==";
/// 4×3 baseline JPEG, flat RGB (12,34,56).
const JPEG_4X3: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBT/wAARCAADAAQDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD8+qKKK+oPnD//2Q==";

fn png_attachment() -> Attachment {
    Attachment {
        data: PNG_3X2.to_string(),
        mime: "image/png".to_string(),
        ..Attachment::default()
    }
}

fn wait_until<F>(deadline: Duration, mut check: F) -> bool
where
    F: FnMut() -> bool,
{
    let start = Instant::now();
    while start.elapsed() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// Poll until the attachment resolves, then return its slot.
fn settle(loader: &Loader, prepared: &Prepared) -> Slot {
    assert!(
        wait_until(Duration::from_secs(5), || !matches!(
            loader.slot(prepared),
            Slot::Pending
        )),
        "job never finished"
    );
    loader.slot(prepared)
}

/// The caller returns from `prepare` without decoding, and the worker produces
/// the exact dimensions and pixels of the encoded fixture.
#[test]
fn inline_png_decodes_real_dimensions_and_pixels() {
    let loader = Loader::new(Limits::default());
    let prepared = loader.prepare("s1", &png_attachment());
    assert!(matches!(loader.slot(&prepared), Slot::Pending));
    let Slot::Ready(image) = settle(&loader, &prepared) else {
        panic!("png must decode");
    };
    assert_eq!((image.width, image.height), (3, 2));
    assert_eq!(image.natural, (3, 2));
    assert_eq!(image.rgba.len(), 3 * 2 * 4);
    assert_eq!(&image.rgba[0..4], &[255, 0, 0, 255], "top-left red");
    assert_eq!(&image.rgba[4..8], &[0, 255, 0, 255], "top-middle green");
    assert_eq!(&image.rgba[8..12], &[0, 0, 255, 255], "top-right blue");
    assert_eq!(&image.rgba[16..20], &[10, 20, 30, 255], "bottom-middle");
    assert_eq!(&image.rgba[20..24], &[200, 100, 50, 255], "bottom-right");
}

#[test]
fn inline_jpeg_decodes_dimensions_and_a_flat_colour() {
    let loader = Loader::new(Limits::default());
    let attachment = Attachment {
        data: JPEG_4X3.to_string(),
        mime: "image/jpeg".to_string(),
        ..Attachment::default()
    };
    let prepared = loader.prepare("s1", &attachment);
    let Slot::Ready(image) = settle(&loader, &prepared) else {
        panic!("jpeg must decode");
    };
    assert_eq!((image.width, image.height), (4, 3));
    let centre = (4 * 2 * 4) + 4; // row 1, column 1
    for (got, want) in image.rgba[centre..centre + 3].iter().zip([12u8, 34, 56]) {
        assert!(got.abs_diff(want) <= 8, "colour drifted: {got} vs {want}");
    }
    assert_eq!(image.rgba[centre + 3], 255);
}

/// A bigger-than-cap image is downscaled, and `natural` keeps the file's size.
#[test]
fn an_oversized_image_is_downscaled_to_the_edge_cap() {
    let limits = Limits {
        max_edge: 2,
        ..Limits::default()
    };
    let loader = Loader::new(limits);
    let prepared = loader.prepare("s1", &png_attachment());
    let Slot::Ready(image) = settle(&loader, &prepared) else {
        panic!("downscaled png must decode");
    };
    assert_eq!(image.natural, (3, 2));
    assert_eq!((image.width, image.height), (2, 1));
    assert_eq!(image.rgba.len(), 2 * 1 * 4);
}

/// The pixel cap is checked from the header, and the placeholder carries the
/// real count (3×2 = 6) rather than the limit.
#[test]
fn the_pixel_cap_reports_the_real_dimensions() {
    let limits = Limits {
        max_pixels: 1,
        ..Limits::default()
    };
    let loader = Loader::new(limits);
    let prepared = loader.prepare("s1", &png_attachment());
    assert_eq!(
        settle(&loader, &prepared),
        Slot::Placeholder(Placeholder::TooManyPixels {
            pixels: 6,
            limit: 1
        })
    );
}

/// The real `eix_core::event` payload: a modern blob-only attachment and a
/// legacy inline one side by side.
#[test]
fn transcript_payload_yields_both_wire_shapes() {
    let payload = serde_json::json!({
        "text": "look",
        "images": [
            {"path": "shot.png", "mime": "image/png", "blob": "a".repeat(64), "bytes": 4242},
            {"path": "old.png", "mime": "image/png", "data": PNG_3X2}
        ]
    });
    let images = transcript_images(&payload);
    assert_eq!(images.len(), 2);
    assert_eq!(images[0].blob.as_deref(), Some("a".repeat(64).as_str()));
    assert!(images[0].data.is_empty(), "modern prompts carry no bytes");
    assert_eq!(images[0].bytes, Some(4242));
    assert_eq!(images[1].data, PNG_3X2);
    assert!(images[1].blob.is_none());
}

/// The documented gap: a blob with no injected fetch route is a placeholder,
/// nothing is queued, and no request leaves the process.
#[test]
fn blob_without_a_fetch_route_reports_the_gap() {
    let loader = Loader::new(Limits::default());
    let attachment = Attachment {
        path: "computer-only.png".to_string(),
        mime: "image/png".to_string(),
        blob: Some("b".repeat(64)),
        ..Attachment::default()
    };
    let prepared = loader.prepare("s1", &attachment);
    assert_eq!(
        prepared.placeholder(),
        Some(&Placeholder::BlobUnavailable("b".repeat(64)))
    );
    assert_eq!(loader.in_flight_len(), 0);
}

/// An injected fetcher is used and its bytes decode through the same path; an
/// unknown id is a fetch failure, never a panic.
#[test]
fn an_injected_fetcher_resolves_a_blob() {
    let png = PNG_3X2.to_string();
    let fetch: BlobFetch = Box::new(move |_session: &str, blob: &str| {
        (blob == "f".repeat(64))
            .then(|| wire::decode_inline(&png).ok())
            .flatten()
    });
    let loader = Loader::with_blob_fetch(Limits::default(), Some(fetch));
    let attachment = Attachment {
        mime: "image/png".to_string(),
        blob: Some("f".repeat(64)),
        ..Attachment::default()
    };
    let prepared = loader.prepare("s1", &attachment);
    let Slot::Ready(image) = settle(&loader, &prepared) else {
        panic!("injected fetch must produce pixels");
    };
    assert_eq!((image.width, image.height), (3, 2));
    let missing = Attachment {
        mime: "image/png".to_string(),
        blob: Some("e".repeat(64)),
        ..Attachment::default()
    };
    let prepared = loader.prepare("s1", &missing);
    assert_eq!(
        settle(&loader, &prepared),
        Slot::Placeholder(Placeholder::FetchFailed)
    );
}

/// A remote URL is never fetched and a desktop path is never opened.
#[test]
fn remote_urls_and_desktop_paths_are_placeholders_not_requests() {
    let loader = Loader::new(Limits::default());
    let remote = Attachment {
        path: "https://example.com/a.png".to_string(),
        mime: "image/png".to_string(),
        ..Attachment::default()
    };
    assert_eq!(
        loader.prepare("s1", &remote).placeholder(),
        Some(&Placeholder::RemoteUrl("https://example.com/a.png".into()))
    );
    let local = Attachment {
        path: "/home/user/shot.png".to_string(),
        mime: "image/png".to_string(),
        ..Attachment::default()
    };
    assert_eq!(
        loader.prepare("s1", &local).placeholder(),
        Some(&Placeholder::LocalPath("/home/user/shot.png".into()))
    );
    assert_eq!(loader.in_flight_len(), 0, "no I/O was attempted");
}

#[test]
fn unsupported_and_oversized_payloads_are_rejected_before_decode() {
    // A real 1×1 GIF: valid image data, but not a supported format here. It is
    // sniffed and rejected on the worker, so the result arrives through a slot.
    let loader = Loader::new(Limits::default());
    let gif = Attachment {
        data: "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==".to_string(),
        mime: "image/gif".to_string(),
        ..Attachment::default()
    };
    let prepared = loader.prepare("s1", &gif);
    assert_eq!(
        settle(&loader, &prepared),
        Slot::Placeholder(Placeholder::UnsupportedFormat("gif".to_string()))
    );
    // The byte cap is checked from the base64 length, before any job exists.
    let limits = Limits {
        max_bytes: 32,
        ..Limits::default()
    };
    let loader = Loader::new(limits);
    let huge = Attachment {
        data: "A".repeat(4_000),
        mime: "image/png".to_string(),
        ..Attachment::default()
    };
    match loader.prepare("s1", &huge).placeholder() {
        Some(Placeholder::TooLarge { limit, .. }) => assert_eq!(*limit, 32),
        other => panic!("oversized inline payload must be refused: {other:?}"),
    }
    assert_eq!(loader.in_flight_len(), 0, "rejected before any job");
}

/// A hundred preparations of one payload leave one job, and every prepared
/// handle is served from the cache afterwards.
#[test]
fn a_hundred_preparations_of_one_payload_leave_one_job() {
    let loader = Loader::new(Limits::default());
    let prepared: Vec<Prepared> = (0..100)
        .map(|_| loader.prepare("s1", &png_attachment()))
        .collect();
    assert_eq!(loader.in_flight_len(), 1, "one payload, one job");
    assert!(matches!(settle(&loader, &prepared[0]), Slot::Ready(_)));
    let Slot::Ready(image) = loader.slot(&prepared[99]) else {
        panic!("cache must serve every duplicate");
    };
    assert_eq!((image.width, image.height), (3, 2));
    assert_eq!(loader.in_flight_len(), 0);
}

/// A saturated queue returns `Busy` without blocking; jobs that fit are parked
/// (not dropped) and proceed once the worker frees up. The fetcher blocks, which
/// makes the queue state deterministic.
#[test]
fn a_full_queue_returns_busy_without_growing_or_blocking() {
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release = Arc::new(Mutex::new(release_rx));
    let fetch: BlobFetch = Box::new(move |_session: &str, _blob: &str| {
        let _ = started_tx.send(());
        let Ok(release) = release.lock() else {
            return None;
        };
        let _ = release.recv();
        None
    });
    let limits = Limits {
        queue: 1,
        ..Limits::default()
    };
    let loader = Loader::with_blob_fetch(limits, Some(fetch));
    let blob = |id: char| Attachment {
        mime: "image/png".to_string(),
        blob: Some(id.to_string().repeat(64)),
        ..Attachment::default()
    };
    let running = loader.prepare("s1", &blob('a'));
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker is inside the fetch");
    // The caller returned while the worker is blocked: no UI stall.
    let buffered = loader.prepare("s1", &blob('b'));
    let parked = loader.prepare("s1", &blob('c'));
    // Channel 1 taken by `b`, parked set 1 taken by `c`: the fourth is refused.
    let refused = loader.prepare("s1", &blob('d'));
    assert_eq!(refused.placeholder(), Some(&Placeholder::Busy));
    assert_eq!(loader.in_flight_len(), 3, "running + buffered + parked");
    for prepared in [&running, &buffered, &parked] {
        assert!(matches!(loader.slot(prepared), Slot::Pending));
    }
    // Release the worker: `poll` drains the parked job and everything resolves.
    drop(release_tx);
    assert!(wait_until(Duration::from_secs(5), || {
        loader.poll();
        loader.in_flight_len() == 0
    }));
    for prepared in [&running, &buffered, &parked] {
        assert_eq!(
            loader.slot(prepared),
            Slot::Placeholder(Placeholder::FetchFailed)
        );
    }
}

/// A payload that is not base64 fails on the worker and is remembered, so the
/// draw loop shows the placeholder instead of retrying every frame. `clear`
/// resets that, which is how a transient failure is retried.
#[test]
fn a_broken_payload_fails_once_and_stays_failed() {
    let loader = Loader::new(Limits::default());
    let attachment = Attachment {
        data: "not base64!".to_string(),
        mime: "image/png".to_string(),
        ..Attachment::default()
    };
    let prepared = loader.prepare("s1", &attachment);
    assert_eq!(
        settle(&loader, &prepared),
        Slot::Placeholder(Placeholder::DecodeFailed)
    );
    let again = loader.prepare("s1", &attachment);
    assert_eq!(again.placeholder(), None, "the key is known");
    assert_eq!(
        loader.slot(&again),
        Slot::Placeholder(Placeholder::DecodeFailed)
    );
    assert_eq!(loader.in_flight_len(), 0, "no retry loop");
    loader.clear();
    let retried = loader.prepare("s1", &attachment);
    assert_eq!(retried.placeholder(), None, "queued again after a clear");
    assert!(wait_until(Duration::from_secs(5), || matches!(
        loader.slot(&retried),
        Slot::Placeholder(Placeholder::DecodeFailed)
    )));
}

/// Identical bytes in two sessions are distinct entries, and a session switch
/// drops the previous transcript's pixels instead of serving them.
#[test]
fn the_loader_does_not_serve_an_old_session_to_a_new_one() {
    let loader = Loader::new(Limits::default());
    let old = loader.prepare("old", &png_attachment());
    assert!(matches!(settle(&loader, &old), Slot::Ready(_)));
    loader.retain_session("new");
    let old_again = loader.prepare("old", &png_attachment());
    assert_eq!(old_again.key(), old.key(), "same session, same identity");
    assert!(
        matches!(loader.slot(&old_again), Slot::Pending),
        "evicted pixels are queued again, not served"
    );
    let new = loader.prepare("new", &png_attachment());
    assert_ne!(new.key(), old.key(), "session is part of the identity");
    assert!(matches!(settle(&loader, &new), Slot::Ready(_)));
}

#[test]
fn fit_never_upscales_and_keeps_aspect_ratio() {
    assert_eq!(fit((100, 50), (400.0, 100.0)), (100.0, 50.0));
    assert_eq!(fit((200, 100), (100.0, 100.0)), (100.0, 50.0));
    assert_eq!(fit((0, 0), (100.0, 100.0)), (0.0, 0.0));
}

#[test]
fn placeholders_say_what_is_missing_without_leaking_a_full_id() {
    let long = "c".repeat(64);
    let text = Placeholder::BlobUnavailable(long.clone()).label();
    assert!(text.contains(&"c".repeat(12)), "{text}");
    assert!(!text.contains(&long), "the label shortens the id");
    assert!(Placeholder::Busy.label().contains("queued"));
    assert!(Placeholder::DecodeFailed.label().contains("decoded"));
    assert!(Placeholder::RemoteUrl("https://a/b.png".into())
        .label()
        .contains("not fetched"));
}
