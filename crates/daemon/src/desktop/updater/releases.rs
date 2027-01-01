use super::{CURRENT, DISK, INVALID, NETWORK, Outcome, Stage, Version};
use reqwest::{Client, Method, Response, Url, header, redirect::Policy};
use serde::Deserialize;
use std::{
    io::{BufWriter, Write},
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const API: &str = "https://api.github.com/repos/basic409/Flint/releases";
const FEED: &str = "https://github.com/basic409/Flint/releases.atom";
const TAG: &str = "https://github.com/basic409/Flint/releases/tag/v";
const LATEST: &str = "https://github.com/basic409/Flint/releases/latest";
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
static API_RETRY_AT: AtomicU64 = AtomicU64::new(0);
const DOWNLOAD: &str = "https://github.com/basic409/Flint/releases/download";
pub(super) const SUMS: &str = "SHA256SUMS.txt";
const LIMIT: u64 = 512 * 1024 * 1024;
const SOURCE: &str = "更新来源或发布文件异常，已停止更新。";

#[derive(Deserialize)]
struct Entry {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    body: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
}

#[derive(Clone)]
pub(super) struct Release {
    pub version: String,
    pub notes: Option<String>,
    pub size: u32,
}

pub(super) fn bundle(version: &str) -> String {
    format!("Flint-v{version}-windows-x64")
}

fn address(version: &str, name: &str) -> String {
    format!("{DOWNLOAD}/v{version}/{name}").replace('+', "%2B")
}

// '+' is the only character in a SemVer tag or bundle name that needs
// escaping. Keep all other path bytes exact, including the '/' boundaries.
fn normalize_plus(value: &str) -> String {
    value.replace("%2B", "+").replace("%2b", "+")
}

fn matches_asset(url: &str, version: &str, name: &str) -> bool {
    url.strip_prefix(DOWNLOAD)
        .is_some_and(|suffix| normalize_plus(suffix) == format!("/v{version}/{name}"))
}

fn select(entries: Vec<Entry>, current: &Version) -> Outcome<Option<Release>> {
    let latest = entries
        .into_iter()
        .filter_map(|entry| {
            let tag = entry.tag_name.strip_prefix('v')?;
            if entry.draft || tag.len() > 64 {
                return None;
            }
            let version = Version::parse(tag).ok()?;
            if !version.cmp_precedence(current).is_gt()
                || (current.pre.is_empty() && (entry.prerelease || !version.pre.is_empty()))
            {
                return None;
            }
            Some((version, entry))
        })
        .max_by(|a, b| a.0.cmp_precedence(&b.0));
    let Some((version, entry)) = latest else {
        return Ok(None);
    };
    let version = version.to_string();
    let asset_size = |name: &str, limit| {
        let mut candidates = entry.assets.iter().filter(|asset| asset.name == name);
        let asset = candidates.next().ok_or(SOURCE)?;
        if candidates.next().is_some()
            || !matches_asset(&asset.browser_download_url, &version, name)
            || !(1..=limit).contains(&asset.size)
        {
            return Err(SOURCE);
        }
        Ok(asset.size as u32)
    };
    asset_size(SUMS, 64 * 1024)?;
    let size = asset_size(&format!("{}.zip", bundle(&version)), LIMIT)?;
    let notes = entry.body.map(|s| s.trim().chars().take(6000).collect());
    Ok(Some(Release {
        version,
        size,
        notes,
    }))
}

fn trusted_redirect(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.fragment().is_none()
        && matches!(
            url.host_str(),
            Some("objects.githubusercontent.com" | "release-assets.githubusercontent.com")
        )
}

fn client() -> Outcome<Client> {
    Client::builder()
        .user_agent("Flint-Desktop-Updater")
        .https_only(true)
        .connect_timeout(Duration::from_secs(8))
        .read_timeout(Duration::from_secs(20))
        .redirect(Policy::none())
        .build()
        .map_err(|_| NETWORK)
}

async fn asset(
    client: &Client,
    method: Method,
    version: &str,
    name: &str,
    timeout: Duration,
) -> Outcome<Response> {
    let mut response = client
        .request(method.clone(), address(version, name))
        .timeout(timeout)
        .send()
        .await
        .map_err(|_| NETWORK)?;
    // The API is fixed. Only exact, reconstructed release URLs may redirect
    // once to GitHub's signed asset storage. Never log signed query strings.
    if response.status().is_redirection() {
        let redirect = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|s| Url::parse(s).ok())
            .filter(trusted_redirect)
            .ok_or(SOURCE)?;
        response = client
            .request(method, redirect)
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| NETWORK)?;
    }
    match response.status().as_u16() {
        200 => Ok(response),
        403 | 429 => Err("GitHub 暂时限制了请求，请稍后重试。"),
        300..=399 => Err(SOURCE),
        _ => Err(NETWORK),
    }
}

async fn small(mut response: Response, limit: usize) -> Outcome<Vec<u8>> {
    let mut data = Vec::new();
    while let Some(bytes) = response.chunk().await.map_err(|_| NETWORK)? {
        if bytes.len() > limit - data.len() {
            return Err(SOURCE);
        }
        data.extend_from_slice(&bytes);
    }
    Ok(data)
}

fn retry_at(headers: &header::HeaderMap, now: u64) -> u64 {
    let seconds = |name: &str| headers.get(name)?.to_str().ok()?.parse::<u64>().ok();
    let reset =
        seconds("x-ratelimit-reset").filter(|_| seconds("x-ratelimit-remaining") == Some(0));
    let delay = seconds("retry-after").map(|duration| now.saturating_add(duration));
    reset
        .max(delay)
        .filter(|&time| time > now)
        .unwrap_or(now.saturating_add(60))
}

fn tag_version(link: &str) -> Outcome<Version> {
    let tag = normalize_plus(link.strip_prefix(TAG).ok_or(SOURCE)?);
    if tag.len() > 64 {
        return Err(SOURCE);
    }
    Version::parse(&tag).map_err(|_| SOURCE)
}

fn feed_version(bytes: &[u8]) -> Outcome<Version> {
    const ATOM: &str = "http://www.w3.org/2005/Atom";
    let xml = std::str::from_utf8(bytes).map_err(|_| SOURCE)?;
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 20000,
            ..Default::default()
        },
    )
    .map_err(|_| SOURCE)?;
    let root = doc.root_element();
    if !root.has_tag_name((ATOM, "feed")) {
        return Err(SOURCE);
    }
    root.children()
        .filter(|n| n.has_tag_name((ATOM, "entry")))
        .flat_map(|entry| entry.children())
        .filter(|n| n.has_tag_name((ATOM, "link")) && n.attribute("rel") == Some("alternate"))
        .filter_map(|link| tag_version(link.attribute("href")?).ok())
        .max_by(Version::cmp_precedence)
        .ok_or(SOURCE)
}

// Atom includes prereleases but omits GitHub's prerelease flag. Stable clients
// use GitHub's stable-only redirect instead. Never follow a feed-provided URL.
async fn fallback(client: &Client, current: &Version) -> Outcome<Option<Release>> {
    let version = if current.pre.is_empty() {
        let response = client
            .head(LATEST)
            .timeout(CHECK_TIMEOUT)
            .send()
            .await
            .map_err(|_| NETWORK)?;
        if !response.status().is_redirection() {
            return Err(NETWORK);
        }
        let link = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or(SOURCE)?;
        let version = tag_version(link)?;
        if !version.pre.is_empty() {
            return Err(SOURCE);
        }
        version
    } else {
        let response = client
            .get(FEED)
            .timeout(CHECK_TIMEOUT)
            .send()
            .await
            .map_err(|_| NETWORK)?;
        if response.status() != 200 {
            return Err(NETWORK);
        }
        feed_version(&small(response, 1024 * 1024).await?)?
    };
    if !version.cmp_precedence(current).is_gt() {
        return Ok(None);
    }
    let version = version.to_string();
    let zip = format!("{}.zip", bundle(&version));
    let size = asset(client, Method::HEAD, &version, &zip, CHECK_TIMEOUT)
        .await?
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (1..=LIMIT).contains(n))
        .ok_or(SOURCE)?;
    asset(client, Method::HEAD, &version, SUMS, CHECK_TIMEOUT).await?;
    Ok(Some(Release {
        version,
        notes: None,
        size: size as u32,
    }))
}

pub(super) async fn check() -> Outcome<Option<Release>> {
    let current = Version::parse(CURRENT).map_err(|_| "当前构建没有可比较的发布版本。")?;
    let client = client()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| NETWORK)?
        .as_secs();
    if now < API_RETRY_AT.load(Ordering::Relaxed) {
        return fallback(&client, &current).await;
    }
    let response = client
        .get(API)
        .timeout(CHECK_TIMEOUT)
        .send()
        .await
        .map_err(|_| NETWORK)?;
    if response.status() == 429
        || (response.status() == 403
            && (response
                .headers()
                .get("x-ratelimit-remaining")
                .is_some_and(|h| h == "0")
                || response.headers().contains_key(header::RETRY_AFTER)))
    {
        API_RETRY_AT.store(retry_at(response.headers(), now), Ordering::Relaxed);
        return fallback(&client, &current).await;
    }
    if response.status() != 200 {
        return Err(NETWORK);
    }
    let more = response
        .headers()
        .get_all(header::LINK)
        .iter()
        .any(|value| {
            value
                .to_str()
                .is_ok_and(|links| links.contains("rel=\"next\""))
        });
    let bytes = small(response, 4 * 1024 * 1024).await?;
    let found = select(
        serde_json::from_slice(&bytes).map_err(|_| SOURCE)?,
        &current,
    )?;
    if current.pre.is_empty() && more && found.is_none() {
        return fallback(&client, &current).await;
    }
    Ok(found)
}

pub(super) async fn download(
    release: &Release,
    stage: &mut Stage,
    progress: &AtomicU32,
) -> Outcome<()> {
    let client = client()?;
    let response = asset(
        &client,
        Method::GET,
        &release.version,
        SUMS,
        Duration::from_secs(20),
    )
    .await?;
    let sums = small(response, 64 * 1024).await?;
    let name = format!("{}.zip", bundle(&release.version));
    stage.save_checksums(&name, &sums)?;
    let mut response = asset(
        &client,
        Method::GET,
        &release.version,
        &name,
        Duration::from_secs(600),
    )
    .await?;
    if response
        .content_length()
        .is_some_and(|size| size != u64::from(release.size))
    {
        return Err(INVALID);
    }
    let mut file = BufWriter::with_capacity(256 * 1024, stage.create(&name).map_err(|_| DISK)?);
    let mut size = 0;
    while let Some(chunk) = response.chunk().await.map_err(|_| NETWORK)? {
        if chunk.len() > (release.size - size) as usize {
            return Err(INVALID);
        }
        file.write_all(&chunk).map_err(|_| DISK)?;
        size += chunk.len() as u32;
        progress.store(size, Ordering::Relaxed);
    }
    file.flush().map_err(|_| DISK)?;
    if size != release.size {
        return Err(INVALID);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(version: &str) -> Entry {
        Entry {
            tag_name: format!("v{version}"),
            draft: false,
            prerelease: version.contains('-'),
            body: None,
            assets: [SUMS.to_owned(), format!("{}.zip", bundle(version))]
                .into_iter()
                .map(|name| Asset {
                    browser_download_url: address(version, &name),
                    name,
                    size: 123,
                })
                .collect(),
        }
    }
    #[test]
    fn rate_limit_respects_both_reset_and_retry_after() {
        let mut headers = header::HeaderMap::new();
        assert_eq!(retry_at(&headers, 100), 160);
        headers.insert(
            "x-ratelimit-reset",
            header::HeaderValue::from_static("3600"),
        );
        headers.insert(
            "x-ratelimit-remaining",
            header::HeaderValue::from_static("0"),
        );
        assert_eq!(retry_at(&headers, 100), 3600);
        headers.insert(header::RETRY_AFTER, header::HeaderValue::from_static("120"));
        assert_eq!(retry_at(&headers, 3590), 3710);
    }

    #[test]
    fn feed_uses_only_direct_official_release_links() {
        let feed =
            |items: &str| format!(r#"<feed xmlns="http://www.w3.org/2005/Atom">{items}</feed>"#);
        let entry = |url: &str| format!(r#"<entry><link rel="alternate" href="{url}"/></entry>"#);
        let items = ["0.2.0-alpha.2", "0.2.0-alpha.10%2Bbuild.1", "0.1.0"]
            .map(|v| entry(&format!("{TAG}{v}")))
            .join("");
        let nested = format!("<content>{}</content>", entry(&format!("{TAG}9.0.0")));
        let other = entry("https://github.com/other/Flint/releases/tag/v8.0.0");
        let malformed = entry(&format!("{TAG}7.0.0/download"));
        let invalid = format!("{nested}{other}{malformed}");
        assert!(feed_version(feed(&invalid).as_bytes()).is_err());
        assert!(feed_version(b"<feed>").is_err());
        assert_eq!(
            feed_version(feed(&(items + &invalid)).as_bytes())
                .expect("release")
                .to_string(),
            "0.2.0-alpha.10+build.1"
        );
    }

    #[test]
    fn build_metadata_is_decoded_only_in_expected_asset_paths() {
        let version = "1.0.0+win.1";
        let name = "Flint-v1.0.0+win.1-windows-x64.zip";
        let url = format!("{DOWNLOAD}/v1.0.0%2Bwin.1/Flint-v1.0.0%2Bwin.1-windows-x64.zip");
        assert!(matches_asset(&url, version, name));
        assert!(matches_asset(&url.replace("%2B", "+"), version, name));
        for bad in [
            url.replace("%2B", "%2F"),
            url.replace("/v1", "/other/v1"),
            url.replace("github.com", "example.invalid"),
            url.replace(".zip", ".exe"),
        ] {
            assert!(!matches_asset(&bad, version, name));
        }
    }

    #[test]
    fn channels_and_precedence() {
        let latest = |current: &str, tags: &[&str]| {
            select(
                tags.iter().map(|v| entry(v)).collect(),
                &Version::parse(current).expect("version"),
            )
            .expect("metadata")
            .map(|r| r.version)
        };
        assert_eq!(
            latest("0.1.0-alpha", &["0.1.1-alpha"]).as_deref(),
            Some("0.1.1-alpha")
        );
        assert_eq!(
            latest("0.1.1-alpha.2", &["0.1.1-alpha.10", "0.1.1-alpha.3"]).as_deref(),
            Some("0.1.1-alpha.10")
        );
        assert_eq!(
            latest("0.1.1-alpha", &["0.1.1", "0.1.1-beta"]).as_deref(),
            Some("0.1.1")
        );
        assert_eq!(
            latest("0.1.1", &["0.1.1+build", "0.2.0-alpha", "0.1.0"]),
            None
        );
        let mut bad = entry("0.1.2");
        bad.assets[0].browser_download_url = "https://github.com/other/project".into();
        assert!(select(vec![bad], &Version::new(0, 1, 0)).is_err());
    }
    #[test]
    fn only_official_https_asset_hops() {
        for other in [
            "http://objects.githubusercontent.com/",
            "https://objects.githubusercontent.com.example.invalid/",
            "https://release-assets.githubusercontent.com@evil.invalid/",
            "https://objects.githubusercontent.com:8080/",
            "https://github.com/other",
        ] {
            assert!(!trusted_redirect(&Url::parse(other).expect("url")));
        }
        for host in [
            "objects.githubusercontent.com",
            "release-assets.githubusercontent.com",
        ] {
            assert!(trusted_redirect(
                &Url::parse(&format!("https://{host}/file")).expect("url")
            ));
        }
    }
}
