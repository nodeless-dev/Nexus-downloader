use crate::config::Settings;
use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;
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
        .user_agent(concat!("NexusDownloader/", env!("CARGO_PKG_VERSION")))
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
    Url::parse(value)
        .ok()
        .filter(cdn_allowed)
        .map(|url| url.into())
}

pub async fn download_link(
    client: &Client,
    settings: &Settings,
    game: &str,
    mod_id: u64,
    file_id: u64,
) -> Result<String> {
    // Keep the cookie flow available without leaking cookies to CDN hosts or redirects.
    if !settings.sid_cookie.is_empty() {
        let cookie = if settings.sid_cookie.contains('=') {
            settings.sid_cookie.clone()
        } else {
            format!("nexusmods_session={}", settings.sid_cookie)
        };
        let game_id = api_json(
            client,
            &format!("{API}/games/{game}.json"),
            &settings.api_key,
        )
        .await
        .ok()
        .and_then(|data| data["id"].as_u64());
        if let Some(game_id) = game_id {
            let response = client.post("https://www.nexusmods.com/Core/Libs/Common/Managers/Downloads?GenerateDownloadUrl")
                .header("Cookie", &cookie).header("X-Requested-With", "XMLHttpRequest")
                .header("Origin", "https://www.nexusmods.com")
                .header("Referer", format!("https://www.nexusmods.com/{game}/mods/{mod_id}?tab=files"))
                .form(&[("fid", file_id.to_string()), ("game_id", game_id.to_string())])
                .send().await;
            if let Ok(response) = response {
                if response.status().is_success() {
                    if let Ok(data) = response.json::<Value>().await {
                        if let Some(url) = data["url"].as_str().and_then(validate_download) {
                            return Ok(url);
                        }
                    }
                }
            }
        }
    }
    if settings.api_key.is_empty() {
        bail!("API Key missing. Configure it in API Settings.");
    }
    let links = api_json(client, &format!("{API}/games/{game}/mods/{mod_id}/files/{file_id}/download_link.json"), &settings.api_key).await
        .context("Could not resolve download link; check account permissions or download via the Nexus website")?;
    links
        .as_array()
        .and_then(|links| {
            links
                .iter()
                .find_map(|link| link["URI"].as_str().and_then(validate_download))
        })
        .context("No valid Nexus CDN link returned")
}
