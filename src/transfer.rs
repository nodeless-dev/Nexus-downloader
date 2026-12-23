use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{fs::File, io::AsyncWriteExt, task::JoinSet};

pub type Progress = Arc<dyn Fn(u64, u64) + Send + Sync>;

async fn stream(
    client: &Client,
    url: &str,
    path: &Path,
    range: Option<(u64, u64, u64)>,
    progress: Progress,
) -> Result<u64> {
    let mut request = client.get(url).header("Accept-Encoding", "identity");
    if let Some((start, end, _)) = range {
        request = request.header("Range", format!("bytes={start}-{end}"));
    }
    let response = request
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("CDN connection error or timeout"))?;
    let expected = if let Some((start, end, total)) = range {
        let content_range = format!("bytes {start}-{end}/{total}");
        if response.status() != StatusCode::PARTIAL_CONTENT
            || response
                .headers()
                .get("content-range")
                .and_then(|value| value.to_str().ok())
                != Some(content_range.as_str())
        {
            bail!("CDN did not honor the requested range");
        }
        Some(end - start + 1)
    } else {
        if response.status() != StatusCode::OK {
            bail!("CDN returned HTTP {}", response.status().as_u16());
        }
        response.content_length()
    };
    let mut file = File::create(path)
        .await
        .context("Cannot create partial download")?;
    let mut body = response.bytes_stream();
    let mut written = 0;
    while let Some(data) = body.next().await {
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
    file.flush().await?;
    file.sync_all().await?;
    if expected.is_some_and(|expected| written != expected) {
        bail!("Incomplete download");
    }
    Ok(written)
}

pub async fn download(
    client: &Client,
    url: &str,
    target: &Path,
    streams: usize,
    progress: Progress,
) -> Result<()> {
    let parent = target.parent().context("Invalid download directory")?;
    let mut total = 0;
    let mut ranges = false;
    // Probe a real range: several CDNs omit Accept-Ranges on HEAD even though
    // they support byte ranges. Do not silently disable parallel downloading.
    if let Ok(response) = client
        .get(url)
        .header("Range", "bytes=0-0")
        .header("Accept-Encoding", "identity")
        .send()
        .await
    {
        if response.status() == StatusCode::PARTIAL_CONTENT {
            if let Some(size) = response
                .headers()
                .get("content-range")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("bytes 0-0/"))
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|size| *size > 0)
            {
                total = size;
                ranges = true;
            }
        } else if response.status() == StatusCode::OK {
            total = response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    for attempt in 0..3 {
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
        let outcome: Result<u64> = async {
            if ranges && streams > 1 && total > 3 * 1024 * 1024 {
                let mut tasks = JoinSet::new();
                let counts = Arc::new(Mutex::new(vec![0; streams]));
                for index in 0..streams {
                    let start = index as u64 * total / streams as u64;
                    let end = (index as u64 + 1) * total / streams as u64 - 1;
                    let part = temporary.path().join(index.to_string());
                    let client = client.clone();
                    let url = url.to_owned();
                    let counts = counts.clone();
                    let progress = progress.clone();
                    tasks.spawn(async move {
                        // The callback only mutates in-memory counters; no file is buffered in RAM.
                        let callback: Progress = Arc::new(move |bytes, _| {
                            let mut counts = counts.lock().unwrap();
                            counts[index] = bytes;
                            progress(counts.iter().sum(), total);
                        });
                        stream(&client, &url, &part, Some((start, end, total)), callback).await
                    });
                }
                let mut error = None;
                let mut length = 0;
                while let Some(result) = tasks.join_next().await {
                    match result {
                        Ok(Ok(bytes)) => length += bytes,
                        Ok(Err(failure)) => {
                            error = Some(failure);
                            tasks.abort_all();
                        }
                        Err(failure) if !failure.is_cancelled() => {
                            error = Some(failure.into());
                            tasks.abort_all();
                        }
                        Err(_) => {}
                    }
                }
                if let Some(error) = error {
                    return Err(error);
                }
                let mut output = File::create(&complete).await?;
                for index in 0..streams {
                    let mut part = File::open(temporary.path().join(index.to_string())).await?;
                    tokio::io::copy(&mut part, &mut output).await?;
                }
                output.flush().await?;
                output.sync_all().await?;
                Ok(length)
            } else {
                stream(client, url, &complete, None, progress.clone()).await
            }
        }
        .await;
        match outcome {
            Ok(length) if total == 0 || total == length => {
                // Atomic publication without replacing an existing file, even if a
                // second process created it while the download was running.
                tokio::fs::hard_link(&complete, target).await.context("Cannot publish download; destination exists or filesystem does not support hard links")?;
                progress(length, length);
                return Ok(());
            }
            Err(error) if attempt == 2 => return Err(error),
            Ok(_) if attempt == 2 => bail!("Downloaded size differs from expected size"),
            _ => {}
        }
        ranges = false; // Retry via one stream when a CDN ignores ranges.
        eprintln!("Transfer interrupted; next attempt uses a single connection");
        tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
    }
    unreachable!()
}
