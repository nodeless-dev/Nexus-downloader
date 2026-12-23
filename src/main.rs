mod config;
mod control;
mod nexus;
mod transfer;

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use config::{Settings, SettingsPatch};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, watch};

#[derive(Clone, Serialize)]
struct Job {
    id: String,
    created_at: u64,
    filename: String,
    save_path: String,
    completed_bytes: u64,
    total_bytes: u64,
    progress_percent: u64,
    status: String,
    speed: String,
    game_id: String,
    mod_name: String,
}

struct App {
    settings: Mutex<Settings>,
    config_path: PathBuf,
    downloads: PathBuf,
    jobs: Mutex<BTreeMap<String, Job>>,
    controls: Mutex<BTreeMap<String, watch::Sender<control::Command>>>,
    destinations: Mutex<HashSet<PathBuf>>,
    slots: Arc<Semaphore>,
    pending: Arc<Semaphore>,
    api: reqwest::Client,
    cdn: reqwest::Client,
    streams: usize,
    shutdown: watch::Sender<bool>,
}

struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"success": false, "error": self.1}))).into_response()
    }
}
impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self(StatusCode::BAD_REQUEST, error.to_string())
    }
}
type ApiResult = std::result::Result<Json<Value>, ApiError>;

async fn same_origin(request: axum::extract::Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .unwrap_or("");
    let origin_ok = request.headers().get(header::ORIGIN).is_none_or(|origin| {
        origin
            .to_str()
            .ok()
            .and_then(|origin| url::Url::parse(origin).ok())
            .is_some_and(|origin| {
                matches!(origin.scheme(), "http" | "https") && origin.authority() == host
            })
    });
    if !origin_ok {
        return ApiError(
            StatusCode::FORBIDDEN,
            "Cross-origin requests are not allowed".into(),
        )
        .into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    response.headers_mut().insert(
        header::HeaderName::from_static("referrer-policy"),
        "no-referrer".parse().unwrap(),
    );
    response
}

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(|| async { Html(include_str!("../gui/index.html")) }))
        .route("/index.html", get(|| async { Html(include_str!("../gui/index.html")) }))
        .route("/logo.png", get(logo)).route("/favicon.ico", get(logo))
        .route("/healthz", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/api/settings", get(settings).post(save_settings))
        .route("/api/downloads", get(downloads))
        .route("/api/downloads/{id}", axum::routing::delete(remove_download))
        .route("/api/downloads/{id}/pause", post(pause_download))
        .route("/api/downloads/{id}/resume", post(resume_download))
        .route("/api/analyze", post(analyze))
        .route("/api/download", post(enqueue))
        .route("/api/folder/select", post(folder_select))
        .route("/api/folder/open", post(|| async { Json(json!({"success": false, "error": "Open the mounted downloads folder on your host computer."})) }))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn(same_origin))
        .with_state(app)
}

async fn logo() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/png")],
        include_bytes!("../logo.png").as_slice(),
    )
}
async fn settings(State(app): State<Arc<App>>) -> Json<Value> {
    Json(app.settings.lock().unwrap().public(&app.downloads))
}
async fn save_settings(State(app): State<Arc<App>>, Json(patch): Json<SettingsPatch>) -> ApiResult {
    if let Some(paths) = &patch.custom_paths {
        if paths.len() > 20 || paths.iter().any(|path| path.len() > 4096) {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                "Invalid custom paths".into(),
            ));
        }
    }
    let mut settings = app.settings.lock().unwrap();
    let mut updated = settings.clone();
    updated.update(patch);
    config::save(&app.config_path, &updated).map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot save configuration; previous configuration preserved".into(),
        )
    })?;
    *settings = updated;
    Ok(Json(json!({"success": true})))
}
async fn downloads(State(app): State<Arc<App>>) -> Json<Vec<Job>> {
    Json(app.jobs.lock().unwrap().values().cloned().collect())
}

fn command(app: &App, id: &str, action: control::Command) -> ApiResult {
    let sender = app
        .controls
        .lock()
        .unwrap()
        .get(id)
        .cloned()
        .ok_or_else(|| ApiError(StatusCode::CONFLICT, "Download is no longer active".into()))?;
    let mut jobs = app.jobs.lock().unwrap();
    let job = jobs
        .get_mut(id)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "Download not found".into()))?;
    if job.status == "Completed" || job.status.starts_with("Failed") {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "Download is no longer active".into(),
        ));
    }
    if action == control::Command::Running && job.status != "Paused" {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "Download is not paused".into(),
        ));
    }
    sender
        .send(action)
        .map_err(|_| ApiError(StatusCode::CONFLICT, "Download is no longer active".into()))?;
    job.status = if action == control::Command::Paused {
        "Paused"
    } else {
        "Queued"
    }
    .into();
    job.speed = "0 MB/s".into();
    Ok(Json(json!({"success": true})))
}
async fn pause_download(State(app): State<Arc<App>>, Path(id): Path<String>) -> ApiResult {
    command(&app, &id, control::Command::Paused)
}
async fn resume_download(State(app): State<Arc<App>>, Path(id): Path<String>) -> ApiResult {
    command(&app, &id, control::Command::Running)
}
async fn remove_download(State(app): State<Arc<App>>, Path(id): Path<String>) -> ApiResult {
    app.jobs
        .lock()
        .unwrap()
        .remove(&id)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "Download not found".into()))?;
    if let Some(sender) = app.controls.lock().unwrap().get(&id) {
        let _ = sender.send(control::Command::Cancelled);
    }
    Ok(Json(json!({"success": true})))
}
#[derive(Deserialize)]
struct Analyze {
    url: String,
}
async fn analyze(State(app): State<Arc<App>>, Json(body): Json<Analyze>) -> ApiResult {
    let settings = app.settings.lock().unwrap().clone();
    Ok(Json(
        nexus::analyze(&app.api, body.url.trim(), &settings).await?,
    ))
}
#[derive(Deserialize)]
struct Folder {
    #[serde(default)]
    path: String,
}
async fn folder_select(State(app): State<Arc<App>>, Json(body): Json<Folder>) -> ApiResult {
    let path = config::destination(&app.downloads, body.path.trim(), ".folder-check")?;
    Ok(Json(
        json!({"success": true, "path": path.parent().unwrap().to_string_lossy()}),
    ))
}
#[derive(Deserialize)]
struct Download {
    game_id: String,
    mod_id: Value,
    file_id: Value,
    file_name: String,
    #[serde(default)]
    download_dir: String,
    #[serde(default)]
    mod_name: String,
}

async fn enqueue(State(app): State<Arc<App>>, Json(body): Json<Download>) -> ApiResult {
    if !nexus::game_valid(&body.game_id) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "Invalid game ID".into()));
    }
    let mod_id = nexus::id(&body.mod_id)?;
    let file_id = nexus::id(&body.file_id)?;
    let permit = app.pending.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "Download queue full (32 jobs); try again later".into(),
        )
    })?;
    let output = config::destination(&app.downloads, &body.download_dir, &body.file_name)?;
    if !app.destinations.lock().unwrap().insert(output.clone()) {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "This destination is already queued".into(),
        ));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let save_path = output.to_string_lossy().into_owned();
    {
        let mut jobs = app.jobs.lock().unwrap();
        // Bound in-memory history while preserving every queued/running job.
        if jobs.len() >= 500 {
            let completed = jobs
                .iter()
                .find(|(_, job)| job.status == "Completed" || job.status.starts_with("Failed"))
                .map(|(key, _)| key.clone());
            if let Some(key) = completed {
                jobs.remove(&key);
            }
        }
        jobs.insert(
            id.clone(),
            Job {
                id: id.clone(),
                created_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
                filename: body.file_name,
                save_path: save_path.clone(),
                completed_bytes: 0,
                total_bytes: 0,
                progress_percent: 0,
                status: "Queued".into(),
                speed: "0 KB/s".into(),
                game_id: body.game_id.clone(),
                mod_name: body.mod_name,
            },
        );
    }
    let task_id = id.clone();
    let (requested, requested_rx) = watch::channel(control::Command::Running);
    let (execution, mut execution_rx) = watch::channel(control::Command::Paused);
    app.controls
        .lock()
        .unwrap()
        .insert(id.clone(), requested.clone());
    let mut shutdown = app.shutdown.subscribe();
    tokio::spawn(async move {
        let task = async {
            control::ready(&mut execution_rx).await?;
            let settings = app.settings.lock().unwrap().clone();
            let url = loop {
                control::ready(&mut execution_rx).await?;
                if let Some(job) = app.jobs.lock().unwrap().get_mut(&task_id) {
                    if job.status != "Paused" {
                        job.status = "Resolving".into();
                    }
                }
                tokio::select! {
                    url = nexus::download_link(&app.api, &settings, &body.game_id, mod_id, file_id) => break url?,
                    changed = execution_rx.changed() => { changed.context("Cancelled")?; }
                }
            };
            let speed_sample = Mutex::new((Instant::now(), 0_u64));
            let progress_app = app.clone();
            let progress_id = task_id.clone();
            let progress: transfer::Progress = Arc::new(move |bytes, total| {
                if let Some(job) = progress_app.jobs.lock().unwrap().get_mut(&progress_id) {
                    job.completed_bytes = bytes;
                    job.total_bytes = total;
                    job.progress_percent = if total > 0 {
                        ((bytes as u128 * 100 / total as u128) as u64).min(99)
                    } else {
                        0
                    };
                    if job.status == "Paused" {
                        job.speed = "0 MB/s".into();
                        return;
                    }
                    job.status = "Downloading".into();
                    let mut sample = speed_sample.lock().unwrap();
                    let elapsed = sample.0.elapsed().as_secs_f64();
                    if elapsed >= 0.5 || bytes < sample.1 {
                        job.speed = format!(
                            "{:.1} MB/s",
                            bytes.saturating_sub(sample.1) as f64
                                / elapsed.max(0.001)
                                / 1_048_576.0
                        );
                        *sample = (Instant::now(), bytes);
                    }
                }
            });
            transfer::download(
                &app.cdn,
                &url,
                &output,
                app.streams,
                progress,
                execution_rx.clone(),
            )
            .await
        };
        let managed = control::managed(app.slots.clone(), requested_rx, execution, task);
        tokio::pin!(managed);
        let result = if *shutdown.borrow() {
            let _ = requested.send(control::Command::Cancelled);
            managed.await
        } else {
            tokio::select! {
                result = &mut managed => result,
                _ = shutdown.changed() => {
                    let _ = requested.send(control::Command::Cancelled);
                    managed.await
                },
            }
        };
        if let Some(job) = app.jobs.lock().unwrap().get_mut(&task_id) {
            match result {
                Ok(()) => {
                    job.status = "Completed".into();
                    job.progress_percent = 100;
                }
                Err(error) => job.status = format!("Failed: {error}"),
            }
            job.speed = "0 KB/s".into();
        }
        app.destinations.lock().unwrap().remove(&output);
        app.controls.lock().unwrap().remove(&task_id);
        drop(permit);
    });
    Ok(Json(
        json!({"success": true, "download_id": id, "save_path": save_path}),
    ))
}

fn number(name: &str, default: usize, max: usize) -> Result<usize> {
    let value = std::env::var(name)
        .map(|value| value.parse::<usize>())
        .unwrap_or(Ok(default))?;
    if value == 0 || value > max {
        bail!("{name} must be between 1 and {max}");
    }
    Ok(value)
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--healthcheck") {
        let response = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?
            .get("http://127.0.0.1:8000/healthz")
            .send()
            .await?;
        if !response.status().is_success() {
            bail!("Health check failed");
        }
        return Ok(());
    }
    let data = PathBuf::from(std::env::var_os("NEXUS_DATA_DIR").unwrap_or("data".into()));
    config::private_directory(&data)?;
    let config_path = data.join("config.json");
    let settings = Settings::load(&config_path)?;
    // Rewrite existing settings atomically to enforce private file permissions.
    config::save(&config_path, &settings)?;
    let downloads =
        PathBuf::from(std::env::var_os("NEXUS_DOWNLOAD_DIR").unwrap_or("downloads".into()));
    std::fs::create_dir_all(&downloads)?;
    let downloads = downloads.canonicalize()?;
    let (api, cdn) = nexus::clients()?;
    let (shutdown, _) = watch::channel(false);
    let app = Arc::new(App {
        settings: Mutex::new(settings),
        config_path,
        downloads,
        jobs: Mutex::new(BTreeMap::new()),
        controls: Mutex::new(BTreeMap::new()),
        destinations: Mutex::new(HashSet::new()),
        slots: Arc::new(Semaphore::new(number("NEXUS_MAX_DOWNLOADS", 2, 8)?)),
        pending: Arc::new(Semaphore::new(32)),
        api,
        cdn,
        streams: number("NEXUS_DOWNLOAD_STREAMS", 8, 8)?,
        shutdown,
    });
    let address = std::env::var("NEXUS_LISTEN").unwrap_or("127.0.0.1:8000".into());
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .context("Cannot bind HTTP server")?;
    println!("Nexus Downloader (Rust) listening on {address}");
    let signal_app = app.clone();
    axum::serve(listener, router(app.clone()))
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{SignalKind, signal};
                let mut terminate =
                    signal(SignalKind::terminate()).expect("Cannot listen for SIGTERM");
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
            let _ = signal_app.shutdown.send(true);
        })
        .await?;
    let _ = tokio::time::timeout(Duration::from_secs(5), app.pending.acquire_many(32)).await;
    Ok(())
}

#[cfg(test)]
mod tests;
