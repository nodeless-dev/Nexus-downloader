use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

fn fixture() -> (tempfile::TempDir, Arc<App>) {
    let temp = tempfile::tempdir().unwrap();
    let downloads = temp.path().canonicalize().unwrap();
    let (api, cdn) = nexus::clients().unwrap();
    let (shutdown, _) = watch::channel(false);
    let app = Arc::new(App {
        settings: Mutex::new(Settings::default()),
        config_path: temp.path().join("data/config.json"),
        downloads,
        jobs: Mutex::new(BTreeMap::new()),
        controls: Mutex::new(BTreeMap::new()),
        destinations: Mutex::new(HashSet::new()),
        slots: Arc::new(Semaphore::new(2)),
        pending: Arc::new(Semaphore::new(32)),
        api,
        cdn,
        streams: 4,
        shutdown,
    });
    (temp, app)
}

async fn request(app: Arc<App>, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let response = router(app)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("host", "localhost:8000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 100_000).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[test]
fn strict_urls_and_cdn_hosts() {
    assert_eq!(
        nexus::parse_page("https://www.nexusmods.com/skyrimspecialedition/mods/123?tab=files")
            .unwrap(),
        ("skyrimspecialedition".into(), "123".into(), false)
    );
    assert!(
        nexus::parse_page("https://next.nexusmods.com/games/fallout4/collections/abc123")
            .unwrap()
            .2
    );
    for bad in [
        "https://evil.com/nexusmods.com/game/mods/1",
        "https://nexusmods.com.evil.com/game/mods/1",
        "http://www.nexusmods.com/game/mods/1",
        "https://www.nexusmods.com/game/mods/no",
    ] {
        assert!(nexus::parse_page(bad).is_err(), "{bad}");
    }
    for bad in [
        "http://cf-files.nexusmods.com/file",
        "https://nexusmods.com.evil.test/file",
        "https://127.0.0.1/file",
        "https://user:pass@nexusmods.com/file",
    ] {
        assert!(!nexus::cdn_allowed(&url::Url::parse(bad).unwrap()));
    }
    assert!(nexus::cdn_allowed(
        &url::Url::parse("https://cf-files.nexusmods.com/file.zip").unwrap()
    ));
}

#[test]
fn destination_preserves_files_and_rejects_traversal() {
    let (temp, app) = fixture();
    for bad in [
        "../escape.zip",
        "..\\escape.zip",
        "CON.zip",
        "name:stream.zip",
        "..",
        "",
        "bad\0.zip",
    ] {
        assert!(
            config::destination(&app.downloads, "", bad).is_err(),
            "{bad}"
        );
    }
    assert!(config::destination(&app.downloads, "../escape", "file.zip").is_err());
    std::fs::write(temp.path().join("existing.zip"), b"original").unwrap();
    assert!(config::destination(&app.downloads, "", "existing.zip").is_err());
    assert_eq!(
        std::fs::read(temp.path().join("existing.zip")).unwrap(),
        b"original"
    );
    assert!(
        config::destination(&app.downloads, "skyrim", "mod.zip")
            .unwrap()
            .ends_with("skyrim/mod.zip")
    );
}

#[cfg(unix)]
#[test]
fn destination_rejects_symlink_escape() {
    let (temp, app) = fixture();
    let other = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(other.path(), temp.path().join("link")).unwrap();
    assert!(config::destination(&app.downloads, "link/created", "file.zip").is_err());
    assert!(!other.path().join("created").exists());
}

#[tokio::test]
async fn credentials_are_private_masked_and_not_erased_by_path_changes() {
    let (_temp, app) = fixture();
    let (status, _) = request(
        app.clone(),
        "POST",
        "/api/settings",
        json!({"api_key": "test-secret-key", "sid_cookie": "test-secret-cookie"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, public) = request(app.clone(), "GET", "/api/settings", json!({})).await;
    assert!(!public.to_string().contains("test-secret"));
    assert_eq!(public["api_key"], config::MASK);
    request(
        app.clone(),
        "POST",
        "/api/settings",
        json!({"custom_paths": ["skyrim"]}),
    )
    .await;
    request(
        app.clone(),
        "POST",
        "/api/settings",
        json!({"api_key": config::MASK, "sid_cookie": config::MASK}),
    )
    .await;
    let saved = Settings::load(&app.config_path).unwrap();
    assert_eq!(saved.api_key, "test-secret-key");
    assert_eq!(saved.sid_cookie, "test-secret-cookie");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&app.config_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(app.config_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    request(
        app.clone(),
        "POST",
        "/api/settings",
        json!({"api_key": "", "sid_cookie": ""}),
    )
    .await;
    assert!(Settings::load(&app.config_path).unwrap().api_key.is_empty());
    for path in [
        "/gui_config.json",
        "/data/config.json",
        "/.git/config",
        "/src/main.rs",
    ] {
        assert_eq!(
            request(app.clone(), "GET", path, json!({})).await.0,
            StatusCode::NOT_FOUND
        );
    }
}

#[tokio::test]
async fn accepts_lan_addresses_and_hostnames() {
    let (_temp, app) = fixture();
    for host in ["192.168.100.200:8000", "nexus.local:8000", "localhost:8000"] {
        for origin in [None, Some(format!("http://{host}"))] {
            let mut builder = Request::builder().uri("/api/settings").header("host", host);
            if let Some(origin) = origin {
                builder = builder.header("origin", origin);
            }
            let response = router(app.clone())
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{host}");
        }
    }
}

#[tokio::test]
async fn rejects_cross_origin_requests_bad_json_and_full_queue() {
    let (_temp, app) = fixture();
    for (host, origin) in [
        ("192.168.100.200:8000", "http://evil.test"),
        ("localhost:8000", "https://evil.test"),
    ] {
        let response = router(app.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/settings")
                    .header("host", host)
                    .header("origin", origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let response = router(app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/download")
                .header("host", "localhost:8000")
                .header("content-type", "application/json")
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let _full = app.pending.acquire_many(32).await.unwrap();
    let (status, _) = request(
        app.clone(),
        "POST",
        "/api/download",
        json!({"game_id": "fallout4", "mod_id": 1, "file_id": "2", "file_name": "mod.zip"}),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(app.jobs.lock().unwrap().is_empty());
}

async fn fake_cdn(
    mode: &'static str,
) -> (
    String,
    Vec<u8>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let data: Vec<u8> = (0..4 * 1024 * 1024).map(|n| (n % 251) as u8).collect();
    let body = Arc::new(data.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let service = Router::new().route(
        "/file",
        get(
            move |headers: axum::http::HeaderMap, method: axum::http::Method| {
                let data = body.clone();
                let calls = observed.clone();
                async move {
                    if method == axum::http::Method::HEAD {
                        return (
                            StatusCode::OK,
                            [
                                ("content-length", data.len().to_string()),
                                ("accept-ranges", "bytes".into()),
                            ],
                            Body::empty(),
                        )
                            .into_response();
                    }
                    calls.fetch_add(1, Ordering::SeqCst);
                    if mode == "fail" {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    if mode == "truncate" {
                        let stream = futures_util::stream::iter(vec![
                            Ok::<_, std::io::Error>(vec![1_u8; 100]),
                            Err(std::io::Error::other("connection lost")),
                        ]);
                        return (
                            StatusCode::OK,
                            [("content-length", data.len().to_string())],
                            Body::from_stream(stream),
                        )
                            .into_response();
                    }
                    if mode != "ignore" {
                        if let Some(range) = headers.get("range") {
                            let range = range.to_str().unwrap().strip_prefix("bytes=").unwrap();
                            let (start, end) = range.split_once('-').unwrap();
                            let start: usize = start.parse().unwrap();
                            let end: usize = end.parse().unwrap();
                            let content_range = if mode == "wrong-range" && range != "0-0" {
                                "bytes 0-0/1".into()
                            } else {
                                format!("bytes {start}-{end}/{}", data.len())
                            };
                            return (
                                StatusCode::PARTIAL_CONTENT,
                                [("content-range", content_range)],
                                data[start..=end].to_vec(),
                            )
                                .into_response();
                        }
                    }
                    (StatusCode::OK, data.as_ref().clone()).into_response()
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, service).await.unwrap();
    });
    (format!("http://{address}/file"), data, calls, task)
}

#[tokio::test]
async fn downloads_exact_bytes_with_ranges_and_single_stream_fallback() {
    for mode in ["normal", "ignore", "wrong-range"] {
        let (url, expected, calls, task) = fake_cdn(mode).await;
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("mod.zip");
        let (_sender, control) = watch::channel(control::Command::Running);
        transfer::download(
            &reqwest::Client::new(),
            &url,
            &target,
            4,
            Arc::new(|_, _| {}),
            control,
        )
        .await
        .unwrap();
        assert_eq!(tokio::fs::read(&target).await.unwrap(), expected, "{mode}");
        assert!(calls.load(Ordering::SeqCst) >= if mode == "normal" { 4 } else { 2 });
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        task.abort();
    }
}

#[tokio::test]
async fn failed_or_incomplete_download_never_publishes_final_file() {
    for mode in ["fail", "truncate"] {
        let (url, _, calls, task) = fake_cdn(mode).await;
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("mod.zip");
        let (_sender, control) = watch::channel(control::Command::Running);
        assert!(
            transfer::download(
                &reqwest::Client::new(),
                &url,
                &target,
                1,
                Arc::new(|_, _| {}),
                control,
            )
            .await
            .is_err()
        );
        assert!(calls.load(Ordering::SeqCst) >= 3);
        assert!(!target.exists());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        task.abort();
    }
}

#[tokio::test]
async fn publishing_does_not_overwrite_existing_file() {
    let (url, _, _, task) = fake_cdn("normal").await;
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("mod.zip");
    let (_sender, control) = watch::channel(control::Command::Running);
    std::fs::write(&target, b"original").unwrap();
    assert!(
        transfer::download(
            &reqwest::Client::new(),
            &url,
            &target,
            1,
            Arc::new(|_, _| {}),
            control,
        )
        .await
        .is_err()
    );
    assert_eq!(std::fs::read(target).unwrap(), b"original");
    task.abort();
}
