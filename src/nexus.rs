use crate::config::Settings;
use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use url::Url;

const API: &str = "https://api.nexusmods.com/v1";

pub fn game_valid(game: &str) -> bool {
    !game.is_empty()
        && game.len() <= 100
        && game.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub fn id(value: &Value) -> Result<u64> {
    let number = value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()));
    number
        .filter(|value| *value > 0)
        .context("Invalid mod or file ID")
}

pub fn parse_page(input: &str) -> Result<(String, String, bool)> {
    let url = Url::parse(input).context("Invalid Nexus Mods URL")?;
    if url.scheme() != "https"
        || !matches!(
            url.host_str(),
            Some("www.nexusmods.com" | "nexusmods.com" | "next.nexusmods.com")
        )
    {
        bail!("Expected an HTTPS Nexus Mods URL");
    }
    let parts: Vec<_> = url.path().trim_matches('/').split('/').collect();
    let parts = if parts.first() == Some(&"games") {
        &parts[1..]
    } else {
        &parts[..]
    };
    if parts.len() != 3 || !game_valid(parts[0]) {
        bail!("Invalid Nexus Mods URL format");
    }
    let collection = parts[1] == "collections";
    if collection {
        if parts[2].is_empty()
            || parts[2].len() > 100
            || !parts[2].bytes().all(|c| c.is_ascii_alphanumeric())
        {
            bail!("Invalid collection slug");
        }
    } else if parts[1] != "mods" || parts[2].parse::<u64>().unwrap_or(0) == 0 {
        bail!("Invalid Nexus Mods URL format");
    }
    Ok((parts[0].to_owned(), parts[2].to_owned(), collection))
}

pub fn cdn_allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url.host_str().is_some_and(|host| {
            ["nexusmods.com", "nexus-cdn.com"]
                .iter()
                .any(|base| host == *base || host.ends_with(&format!(".{base}")))
        })
}

pub fn clients() -> Result<(Client, Client)> {
    let api = Client::builder()
        .user_agent(concat!("NexusDownloader/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let cdn = Client::builder()
        .user_agent("Vortex/1.11.2")
        .http1_only()
        .pool_max_idle_per_host(0)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 || !cdn_allowed(attempt.url()) {
                attempt.error("CDN redirect refused")
            } else {
                attempt.follow()
            }
        }))
        .build()?;
    Ok((api, cdn))
}

pub async fn api_json(client: &Client, url: &str, key: &str) -> Result<Value> {
    for attempt in 0..3 {
        let response = client
            .get(url)
            .header("apikey", key)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Nexus API network error or timeout"))?;
        let status = response.status();
        if (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()) && attempt < 2 {
            let delay = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(2 << attempt)
                .clamp(1, 20);
            tokio::time::sleep(Duration::from_secs(delay)).await;
            continue;
        }
        if !status.is_success() {
            bail!("Nexus API returned HTTP {}", status.as_u16());
        }
        return response
            .json()
            .await
            .context("Invalid Nexus API JSON response");
    }
    unreachable!()
}

pub async fn analyze(client: &Client, input: &str, settings: &Settings) -> Result<Value> {
    let (game, item, collection) = parse_page(input)?;
    if settings.api_key.is_empty() {
        bail!("API Key missing. Configure it in API Settings.");
    }
    if !collection {
        let base = format!("{API}/games/{game}/mods/{item}");
        let details_url = format!("{base}.json");
        let files_url = format!("{base}/files.json");
        let (details, files) = tokio::try_join!(
            api_json(client, &details_url, &settings.api_key),
            api_json(client, &files_url, &settings.api_key),
        )?;
        return Ok(
            json!({"success": true, "game_id": game, "mod_id": item, "mod": details, "files": files["files"].as_array().cloned().unwrap_or_default()}),
        );
    }
    let query = r#"query GetCollectionRevision($domainName: String!, $slug: String!) {
      collection(domainName: $domainName, slug: $slug, viewAdultContent: true) {
        name summary latestPublishedRevision { revisionNumber modFiles { fileId file {
          name sizeInBytes modId version description game { domainName } mod { name }
        } } }
      }
    }"#;
    let response = client
        .post("https://api.nexusmods.com/v2/graphql")
        .header("apikey", &settings.api_key)
        .json(&json!({"query": query, "variables": {"domainName": game, "slug": item}}))
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Collection API network error or timeout"))?;
    if !response.status().is_success() {
        bail!(
            "Collection API returned HTTP {}",
            response.status().as_u16()
        );
    }
    let data: Value = response
        .json()
        .await
        .context("Invalid collection API response")?;
    if data.get("errors").is_some() {
        bail!("Collection API rejected the query");
    }
    let collection = &data["data"]["collection"];
    let revision = &collection["latestPublishedRevision"];
    if revision.is_null() {
        bail!("Collection not found or no published revision");
    }
    let files: Vec<_> = revision["modFiles"].as_array().context("Invalid collection files")?.iter()
        .filter(|entry| entry["file"].is_object()).map(|entry| {
            let file = &entry["file"];
            json!({"file_id": entry["fileId"], "name": file["name"], "version": file["version"],
                "description": file["description"].as_str().unwrap_or(""),
                "size_in_bytes": file["sizeInBytes"].as_u64().or_else(|| file["sizeInBytes"].as_str().and_then(|v| v.parse().ok())).unwrap_or(0),
                "mod_id": file["modId"], "game_id": file["game"]["domainName"].as_str().unwrap_or(&game),
                "mod_name": file["mod"]["name"].as_str().or(file["name"].as_str()).unwrap_or("Mod")})
        }).collect();
    Ok(
        json!({"success": true, "is_collection": true, "game_id": game, "mod_id": item,
        "mod": {"name": collection["name"], "summary": collection["summary"],
            "version": format!("Revision {}", revision["revisionNumber"]), "author": "Nexus Collection", "endorsements": 0, "downloads": 0},
        "files": files}),
    )
}

fn validate_download(value: &str) -> Option<String> {
    Url::parse(value.trim())
        .ok()
        .filter(cdn_allowed)
        .map(|url| url.into())
}

#[derive(Deserialize)]
struct BrowserResponse {
    status: u16,
    location: Option<String>,
    text: String,
}

async fn browser_request(
    method: &str,
    url: &Url,
    cookie: &str,
    referer: &str,
    form: Option<Value>,
) -> Result<BrowserResponse> {
    let python = std::env::var_os("NEXUS_PYTHON").unwrap_or("python".into());
    let helper = std::env::var_os("NEXUS_BROWSER_HELPER")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("browser_request.py")
        });
    // ponytail: one process per browser request; keep the exact upstream client
    // instead of maintaining a second implementation of its TLS/browser profile.
    let mut child = tokio::process::Command::new(python)
        .arg(helper)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Cannot start curl_cffi Chrome client")?;
    {
        let payload = json!({"method": method, "url": url.as_str(), "cookie": cookie, "referer": referer, "form": form});
        let mut input = child
            .stdin
            .take()
            .context("Cannot open Chrome client input")?;
        input
            .write_all(&serde_json::to_vec(&payload)?)
            .await
            .context("Cannot send Chrome client request")?;
        input.shutdown().await?;
    }
    let output = tokio::time::timeout(Duration::from_secs(35), child.wait_with_output())
        .await
        .context("curl_cffi Chrome request timed out")?
        .context("curl_cffi Chrome client failed")?;
    if !output.status.success() {
        bail!("curl_cffi Chrome request failed");
    }
    serde_json::from_slice(&output.stdout).context("Invalid Chrome client response")
}

async fn nxm_download_link(
    client: &Client,
    settings: &Settings,
    cookie: &str,
    game: &str,
    mod_id: u64,
    file_id: u64,
) -> Result<Option<String>> {
    if settings.api_key.is_empty() {
        return Ok(None);
    }
    let mut page = Url::parse(&format!(
        "https://www.nexusmods.com/{game}/mods/{mod_id}?tab=files&file_id={file_id}&nmm=1"
    ))?;
    for _ in 0..4 {
        let response = browser_request(
            "GET",
            &page,
            cookie,
            &format!("https://www.nexusmods.com/{game}/mods/{mod_id}?tab=files"),
            None,
        )
        .await?;
        if (300..400).contains(&response.status) {
            let location = response
                .location
                .as_deref()
                .context("File page redirect has no location")?;
            let next = page.join(location).context("Invalid file page redirect")?;
            if next.scheme() != "https"
                || next.host_str() != Some("www.nexusmods.com")
                || !next.username().is_empty()
                || next.password().is_some()
                || next.port_or_known_default() != Some(443)
            {
                bail!("Unexpected file page redirect");
            }
            page = next;
            continue;
        }
        if !(200..300).contains(&response.status) {
            bail!("Nexus file page returned HTTP {}", response.status);
        }
        let html = response.text;
        for segment in html.split("nxm://").skip(1) {
            let end = segment
                .find(|c: char| c.is_whitespace() || "\"'<>".contains(c))
                .unwrap_or(segment.len());
            let raw = format!("nxm://{}", &segment[..end]).replace("&amp;", "&");
            let Ok(nxm) = Url::parse(&raw) else { continue };
            if !nxm
                .host_str()
                .is_some_and(|host| host.eq_ignore_ascii_case(game))
                || nxm.path().trim_end_matches('/') != format!("/mods/{mod_id}/files/{file_id}")
            {
                continue;
            }
            let parameters: std::collections::HashMap<_, _> = nxm.query_pairs().collect();
            let (Some(key), Some(expires)) = (parameters.get("key"), parameters.get("expires"))
            else {
                continue;
            };
            if key.is_empty() || expires.parse::<u64>().is_err() {
                continue;
            }
            let mut url = Url::parse(&format!(
                "{API}/games/{game}/mods/{mod_id}/files/{file_id}/download_link.json"
            ))?;
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("key", key)
                    .append_pair("expires", expires);
                if let Some(user_id) = parameters.get("user_id") {
                    query.append_pair("user_id", user_id);
                }
            }
            // These are links generated by the authenticated Nexus page. Never
            // log the short-lived NXM credentials or forward cookies to the API/CDN.
            let links = api_json(client, url.as_str(), &settings.api_key).await?;
            if let Some(link) = links.as_array().and_then(|links| {
                links
                    .iter()
                    .find_map(|link| link["URI"].as_str().and_then(validate_download))
            }) {
                return Ok(Some(link));
            }
        }
        return Ok(None);
    }
    bail!("Too many file page redirects")
}

pub async fn download_link(
    client: &Client,
    settings: &Settings,
    game: &str,
    mod_id: u64,
    file_id: u64,
) -> Result<String> {
    let mut cookie_error = String::new();
    // Keep the cookie flow available without leaking cookies to CDN hosts or redirects.
    if !settings.sid_cookie.is_empty() {
        let cookie = if settings.sid_cookie.contains('=') {
            settings.sid_cookie.clone()
        } else {
            format!("nexusmods_session={}", settings.sid_cookie)
        };
        match nxm_download_link(client, settings, &cookie, game, mod_id, file_id).await {
            Ok(Some(link)) => {
                println!("Download link resolved through NXM");
                return Ok(link);
            }
            Ok(None) => cookie_error = "No NXM download link found on the file page".into(),
            Err(error) => cookie_error = error.to_string(),
        }
        let game_id = api_json(
            client,
            &format!("{API}/games/{game}.json"),
            &settings.api_key,
        )
        .await
        .ok()
        .and_then(|data| data["id"].as_u64());
        if let Some(game_id) = game_id {
            let endpoint = Url::parse(
                "https://www.nexusmods.com/Core/Libs/Common/Managers/Downloads?GenerateDownloadUrl",
            )?;
            let response = browser_request(
                "POST",
                &endpoint,
                &cookie,
                &format!("https://www.nexusmods.com/{game}/mods/{mod_id}?tab=files"),
                Some(json!({"fid": file_id.to_string(), "game_id": game_id.to_string()})),
            )
            .await;
            if let Ok(response) = response {
                if (200..300).contains(&response.status) {
                    if let Ok(data) = serde_json::from_str::<Value>(&response.text) {
                        if let Some(url) = data["url"].as_str().and_then(validate_download) {
                            println!("Download link resolved through session cookie");
                            return Ok(url);
                        }
                    }
                } else {
                    cookie_error = format!(
                        "Cookie endpoint returned HTTP {}; {cookie_error}",
                        response.status
                    );
                }
            }
        }
    }
    if settings.api_key.is_empty() {
        bail!("API Key missing. Configure it in API Settings.");
    }
    let links = api_json(
        client,
        &format!("{API}/games/{game}/mods/{mod_id}/files/{file_id}/download_link.json"),
        &settings.api_key,
    )
    .await
    .map_err(|error| {
        anyhow::anyhow!(
            "Could not resolve download link: {error}{}",
            if cookie_error.is_empty() {
                String::new()
            } else {
                format!("; {cookie_error}")
            }
        )
    })?;
    links
        .as_array()
        .and_then(|links| {
            links
                .iter()
                .find_map(|link| link["URI"].as_str().and_then(validate_download))
        })
        .context("No valid Nexus CDN link returned")
}
