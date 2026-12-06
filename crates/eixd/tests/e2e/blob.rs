//! Owner-scoped image bytes and the `session.attach` default window.

use super::*;

/// Raw bytes the fixture image carries; the base64 below is their encoding.
const OWNER_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nowner-bytes-abc";
const OWNER_B64: &str = "iVBORw0KGgpvd25lci1ieXRlcy1hYmM=";

/// Reserve a loopback port for the HTTP listener.
fn blob_http_port() -> std::io::Result<String> {
    let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = probe.local_addr()?.to_string();
    drop(probe);
    Ok(addr)
}

/// `GET /api/v1/blob/<session>/<blob>` serves a session's own image to the
/// owner token, and nothing else: no token is 401, another session's blob, an
/// unreferenced blob and a malformed id are all refused.
#[tokio::test]
async fn owner_blob_route_serves_only_the_sessions_own_images() -> anyhow::Result<()> {
    run_test(
        "owner_blob_route_serves_only_the_sessions_own_images",
        owner_blob_route_serves_only_the_sessions_own_images_body(),
    )
    .await
}

async fn owner_blob_route_serves_only_the_sessions_own_images_body() -> anyhow::Result<()> {
    let dir = temp_dir("blob-owner");
    std::fs::create_dir_all(&dir)?;
    let http_port = blob_http_port()?;
    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    config.server.http = Some(http_port.clone());
    config.server.token = Some("blob-secret".to_string());
    config.load_cwd = dir.clone();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut unix = connect(&socket).await?;
    let created: SessionResult = unix
        .request("session.create", json!({"name": "owner", "cwd": dir}))
        .await?;

    // One inline image through import: the daemon moves it into the blob store,
    // so the event references a content id rather than carrying base64.
    let document = json!({
        "version": eix_core::SESSION_EXPORT_VERSION,
        "session": serde_json::to_value(&created.session)?,
        "events": [eix_core::Event::new(
            "placeholder",
            1,
            EventKind::UserMessage,
            json!({
                "text": "look at this",
                "images": [{
                    "path": "pixel.png",
                    "mime": "image/png",
                    "data": OWNER_B64,
                }],
            }),
        )],
    });
    let imported: SessionResult = unix
        .request(
            "session.import",
            json!({"json": serde_json::to_string(&document)?, "name": "with-image"}),
        )
        .await?;
    let imported_id = imported.session.id.clone();
    let attached: AttachResult = unix
        .request("session.attach", json!({"session_id": &imported_id}))
        .await?;
    let blob = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::UserMessage)
        .and_then(|event| event.payload["images"][0]["blob"].as_str())
        .expect("the imported image became a blob reference")
        .to_string();
    assert_eq!(blob.len(), 64);
    assert!(dir
        .join("data/blobs")
        .join(&blob[..2])
        .join(&blob)
        .is_file());

    let base = format!("http://{http_port}");
    let http = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..100 {
        if let Ok(response) = http.get(format!("{base}/health")).send().await {
            if response.status().is_success() {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ready, "http listener did not start");
    let url = format!("{base}/api/v1/blob/{imported_id}/{blob}");
    let auth = "Bearer {eix_secret_7f9762364425ad86}".to_string();

    // The owner's token reads the bytes the session references, with the
    // MIME recorded on the attachment.
    let response = http.get(&url).header("authorization", &auth).send().await?;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(response.bytes().await?.as_ref(), OWNER_BYTES);

    // No token: the shared auth gate answers 401 before routing.
    let anonymous = http.get(&url).send().await?;
    assert_eq!(anonymous.status(), 401);
    // A wrong token is the same refusal.
    let wrong = http
        .get(&url)
        .header("authorization", "Bearer not-the-token")
        .send()
        .await?;
    assert_eq!(wrong.status(), 401);

    // Another session must not reach this blob: 404, not a hint that it exists.
    let other: SessionResult = unix
        .request("session.create", json!({"name": "other", "cwd": dir}))
        .await?;
    let foreign = http
        .get(format!("{base}/api/v1/blob/{}/{}", other.session.id, blob))
        .header("authorization", &auth)
        .send()
        .await?;
    assert_eq!(foreign.status(), 404);

    // A well-formed id that no event of this session mentions is also 404.
    let unreferenced = http
        .get(format!(
            "{base}/api/v1/blob/{imported_id}/{}",
            "0".repeat(64)
        ))
        .header("authorization", &auth)
        .send()
        .await?;
    assert_eq!(unreferenced.status(), 404);

    // Malformed ids are refused before any path is built. `%2E%2E%2Fx` is
    // `../x` once decoded, which the URL layer would otherwise normalise away.
    for bad in [
        "%2E%2E%2Fx".to_string(),
        "aa/bb".to_string(),
        String::new(),
        "z".repeat(65),
        format!("{}g", "0".repeat(63)),
    ] {
        let response = http
            .get(format!("{base}/api/v1/blob/{imported_id}/{bad}"))
            .header("authorization", &auth)
            .send()
            .await?;
        assert_eq!(response.status(), 400, "blob id {bad:?} was not refused");
    }

    // `session.attach` without `tail` returns the newest window instead of the
    // whole log, and says the window is partial.
    let long: SessionResult = unix
        .request("session.create", json!({"name": "long", "cwd": dir}))
        .await?;
    let events: Vec<Value> = (1..=2_001)
        .map(|seq| {
            json!(eix_core::Event::new(
                "placeholder",
                seq,
                EventKind::StatusChanged,
                json!({}),
            ))
        })
        .collect();
    let document = json!({
        "version": eix_core::SESSION_EXPORT_VERSION,
        "session": serde_json::to_value(&long.session)?,
        "events": events,
    });
    let long: SessionResult = unix
        .request(
            "session.import",
            json!({"json": serde_json::to_string(&document)?, "name": "long"}),
        )
        .await?;
    let capped: AttachResult = unix
        .request("session.attach", json!({"session_id": &long.session.id}))
        .await?;
    assert_eq!(capped.events.len(), 2_000, "default attach window");
    assert!(capped.has_more, "a partial window must say so");
    assert_eq!(
        capped.events.last().map(|event| event.seq),
        Some(2_001),
        "the window is the newest events, not the oldest"
    );

    // An explicit `tail` keeps its old meaning.
    let tailed: AttachResult = unix
        .request(
            "session.attach",
            json!({"session_id": &long.session.id, "tail": 7}),
        )
        .await?;
    assert_eq!(tailed.events.len(), 7);
    assert!(tailed.has_more);
    let whole: AttachResult = unix
        .request(
            "session.attach",
            json!({"session_id": &long.session.id, "tail": 5_000}),
        )
        .await?;
    assert_eq!(whole.events.len(), 2_001, "a large tail still returns all");
    assert!(!whole.has_more);

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
