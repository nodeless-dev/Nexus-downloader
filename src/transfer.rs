use crate::control::{self, Command};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::watch,
    task::JoinSet,
};

pub type Progress = Arc<dyn Fn(u64, u64) + Send + Sync>;

async fn probe(
    client: &Client,
    url: &str,
    control: &mut watch::Receiver<Command>,
) -> Result<(u64, bool)> {
    loop {
        control::ready(control).await?;
        let response = tokio::select! {
            response = client.get(url).header("Range", "bytes=0-0").header("Accept-Encoding", "identity").send() => response,
            changed = control.changed() => { changed.context("Cancelled")?; continue; }
        };
        if let Ok(response) = response {
            if response.status() == StatusCode::PARTIAL_CONTENT {
                if let Some(size) = response
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("bytes 0-0/"))
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|size| *size > 0)
                {
                    return Ok((size, true));
                }
            } else if response.status() == StatusCode::OK {
                return Ok((response.content_length().unwrap_or(0), false));
            }
        }
        return Ok((0, false));
    }
}

async fn stream(
    client: Client,
    url: String,
    path: std::path::PathBuf,
    range: Option<(u64, u64, u64)>,
    progress: Progress,
    mut control: watch::Receiver<Command>,
) -> Result<u64> {
    control::ready(&mut control).await?;
    let mut file = File::create(path)
        .await
        .context("Cannot create partial download")?;
    let mut written = 0;
    let mut expected = range.map(|(start, end, _)| end - start + 1);
    let mut validator = None;
    loop {
        control::ready(&mut control).await?;
        if written > 0 && range.is_none() {
            // A server without byte ranges cannot resume a partial response.
            file.set_len(0).await?;
            file.rewind().await?;
            written = 0;
        }
        progress(written, expected.unwrap_or(0));
        if expected == Some(written) {
            break;
        }
        let mut request = client.get(&url).header("Accept-Encoding", "identity");
        if let Some((start, end, _)) = range {
            request = request.header("Range", format!("bytes={}-{end}", start + written));
            if written > 0 {
                if let Some(value) = &validator {
                    request = request.header("If-Range", value);
                }
            }
        }
        let response = tokio::select! {
            response = request.send() => response.map_err(|_| anyhow::anyhow!("CDN connection error or timeout"))?,
            changed = control.changed() => { changed.context("Cancelled")?; continue; }
        };
        if let Some((start, end, total)) = range {
            let content_range = format!("bytes {}-{end}/{total}", start + written);
            if response.status() != StatusCode::PARTIAL_CONTENT
                || response
                    .headers()
                    .get("content-range")
                    .and_then(|value| value.to_str().ok())
                    != Some(content_range.as_str())
            {
                bail!("CDN did not honor the requested range");
            }
        } else {
            if response.status() != StatusCode::OK {
                bail!("CDN returned HTTP {}", response.status().as_u16());
            }
            let length = response.content_length();
            if expected.is_some() && length.is_some() && expected != length {
                bail!("File size changed during download");
            }
            expected = length;
        }
        if validator.is_none() {
            validator = response
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.starts_with("W/"))
                .map(str::to_owned);
        }
        let mut body = response.bytes_stream();
        let mut interrupted = false;
        loop {
            let data = tokio::select! {
                biased;
                changed = control.changed() => { changed.context("Cancelled")?; interrupted = true; break; },
                data = body.next() => data,
            };
            let Some(data) = data else { break };
            let data = data.map_err(|_| anyhow::anyhow!("Interrupted CDN response"))?;
            written += data.len() as u64;
            if expected.is_some_and(|expected| written > expected) {
                bail!("Response exceeds expected size");
            }
            file.write_all(&data)
                .await
                .context("Cannot write download (disk full or permission denied)")?;
            progress(written, expected.unwrap_or(0));
        }
        drop(body); // Pause closes the connection; the partial file stays on disk.
        file.flush().await?;
        if interrupted {
            continue;
        }
        if expected.is_some_and(|expected| written != expected) {
            bail!("Incomplete download");
        }
        break;
    }
    file.flush().await?;
    file.sync_all().await?;
    Ok(written)
}

pub async fn download(
    client: &Client,
    url: &str,
    target: &Path,
    streams: usize,
    progress: Progress,
    mut control: watch::Receiver<Command>,
) -> Result<()> {
    let parent = target.parent().context("Invalid download directory")?;
    let (total, mut ranges) = probe(client, url, &mut control).await?;
    for attempt in 0..3 {
        control::ready(&mut control).await?;
        let connections = if ranges && total > 3 * 1024 * 1024 {
            streams
        } else {
            1
        };
        println!(
            "Download transport: {connections} HTTP/1.1 connections (attempt {})",
            attempt + 1
        );
        progress(0, total);
        let temporary = tempfile::Builder::new()
            .prefix(".nexus-part-")
            .tempdir_in(parent)?;
        let complete = temporary.path().join("complete");
        let mut tasks = JoinSet::new();
        let counts = Arc::new(Mutex::new(vec![0; connections]));
        for index in 0..connections {
            let part = temporary.path().join(index.to_string());
            let range = if ranges {
                Some((
                    index as u64 * total / connections as u64,
                    (index as u64 + 1) * total / connections as u64 - 1,
                    total,
                ))
            } else {
                None
            };
            let counts = counts.clone();
            let update = progress.clone();
            let callback: Progress = Arc::new(move |bytes, size| {
                let mut counts = counts.lock().unwrap();
                counts[index] = bytes;
                update(counts.iter().sum(), if total > 0 { total } else { size });
            });
            tasks.spawn(stream(
                client.clone(),
                url.to_owned(),
                part,
                range,
                callback,
                control.clone(),
            ));
        }
        let mut failure = None;
        let mut length = 0;
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok(bytes)) => length += bytes,
                Ok(Err(error)) => {
                    failure = Some(error);
                    tasks.abort_all();
                }
                Err(error) if !error.is_cancelled() => {
                    failure = Some(error.into());
                    tasks.abort_all();
                }
                Err(_) => {}
            }
        }
        // All child file handles are closed before temporary-directory cleanup.
        control::ready(&mut control).await?;
        if failure.is_none() && (total == 0 || total == length) {
            let mut output = File::create(&complete).await?;
            let mut buffer = vec![0_u8; 1024 * 1024];
            for index in 0..connections {
                let mut part = File::open(temporary.path().join(index.to_string())).await?;
                loop {
                    control::ready(&mut control).await?;
                    let length = part.read(&mut buffer).await?;
                    if length == 0 {
                        break;
                    }
                    output.write_all(&buffer[..length]).await?;
                }
            }
            output.flush().await?;
            output.sync_all().await?;
            drop(output);
            control::ready(&mut control).await?;
            tokio::fs::hard_link(&complete, target).await.context("Cannot publish download; destination exists or filesystem does not support hard links")?;
            progress(length, length);
            return Ok(());
        }
        if attempt == 2 {
            return Err(failure
                .unwrap_or_else(|| anyhow::anyhow!("Downloaded size differs from expected size")));
        }
        ranges = false;
        eprintln!("Transfer interrupted; next attempt uses a single connection");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1 << attempt)) => {},
            _ = control.changed() => {},
        }
    }
    unreachable!()
}
