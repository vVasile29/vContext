//! `web` connector: crawl a website's HTML pages into markdown.
//!
//! Scope (DESIGN.md §8, POC): a breadth-first crawl from a start URL that
//! stays **same-origin**, imports `text/html` pages, converts them to
//! markdown with `htmd`, and follows `<a href>` links filtered by host /
//! path-prefix / depth / page caps. Non-HTML resources (images, css, pdfs,
//! …) are neither imported nor crawled.
//!
//! Cursor = a JSON map `external_id -> sha256(markdown)`. A page is (re)
//! imported only when its rendered markdown changed, so repeat crawls of an
//! unchanged site are a no-op. Deletions are reported only after a *clean,
//! untruncated* crawl — a transient fetch error or a `maxPages` cutoff
//! never deletes live content.
//!
//! SSRF posture: private/loopback IP literals are refused unless the source
//! is explicitly created with `"allowPrivate": true`; cross-origin redirects
//! are refused at the transport layer. (DNS-rebinding-safe IP pinning is a
//! documented production concern, not a POC one.)

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;
use vctx_core::connect::{
    Capabilities, Connector, ConnectorError, ConnectorResult, Item, ItemAction,
};

pub struct WebConnector;

/// Extensions that mark a URL as a non-page asset (skipped, not crawled).
const ASSET_EXTS: &[&str] = &[
    "css", "js", "mjs", "cjs", "png", "jpg", "jpeg", "gif", "svg", "ico", "webp", "avif", "bmp",
    "pdf", "zip", "gz", "tgz", "tar", "bz2", "7z", "rar", "woff", "woff2", "ttf", "otf", "eot",
    "mp3", "wav", "ogg", "flac", "mp4", "webm", "mov", "avi", "mkv", "json", "xml", "yaml", "yml",
    "rss", "atom", "txt", "csv", "ics", "exe", "dmg", "iso",
];

/// Parsed, validated source config.
struct WebConfig {
    root: Url,
    allowed_hosts: Vec<String>,
    include: Vec<String>,
    exclude: Vec<String>,
    max_pages: usize,
    max_depth: usize,
    content_selector: Option<String>,
}

impl WebConfig {
    fn from(config: &serde_json::Value) -> ConnectorResult<Self> {
        let root_str = config
            .get("root")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ConnectorError::Config("`root` is required (absolute URL)".into()))?;
        let root = Url::parse(root_str)
            .map_err(|e| ConnectorError::Config(format!("`root` is not a valid URL: {e}")))?;
        if root.scheme() != "http" && root.scheme() != "https" {
            return Err(ConnectorError::Config(
                "`root` must be an http(s) URL".into(),
            ));
        }
        let root_host = root
            .host_str()
            .ok_or_else(|| ConnectorError::Config("`root` has no host".into()))?
            .to_ascii_lowercase();
        if !config
            .get("allowPrivate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && private_ip(&root_host)
        {
            return Err(ConnectorError::Config(format!(
                "refusing private/loopback host `{root_host}` (set \"allowPrivate\": true to override)"
            )));
        }

        let str_list = |key: &str| -> Vec<String> {
            config
                .get(key)
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default()
        };

        let mut allowed_hosts = str_list("allowedHosts");
        if allowed_hosts.is_empty() {
            allowed_hosts.push(root_host);
        }
        allowed_hosts
            .iter_mut()
            .for_each(|h| *h = h.to_ascii_lowercase());

        Ok(Self {
            root,
            allowed_hosts,
            include: str_list("include"),
            exclude: str_list("exclude"),
            max_pages: config
                .get("maxPages")
                .and_then(|v| v.as_u64())
                .map(|n| n.min(1000) as usize)
                .unwrap_or(100),
            max_depth: config
                .get("maxDepth")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(2),
            content_selector: config
                .get("contentSelector")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        })
    }

    fn host_allowed(&self, host: Option<&str>) -> bool {
        host.map(|h| {
            let h = h.to_ascii_lowercase();
            self.allowed_hosts.iter().any(|a| a == &h)
        })
        .unwrap_or(false)
    }

    fn path_allowed(&self, path: &str) -> bool {
        if !self.include.is_empty() && !self.include.iter().any(|p| path.starts_with(p.as_str())) {
            return false;
        }
        if self.exclude.iter().any(|p| path.starts_with(p.as_str())) {
            return false;
        }
        true
    }
}

/// Is host an IP literal in a private/loopback/link-local block?
fn private_ip(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
        }
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
        }
        Err(_) => false, // hostnames: allowed (resolution-time pinning is out of POC scope)
    }
}

/// The persisted cursor: rendered-content fingerprints per imported page.
#[derive(Default, Serialize, Deserialize)]
struct Cursor {
    #[serde(default)]
    seen: BTreeMap<String, String>,
}

fn parse_cursor(s: &str) -> BTreeMap<String, String> {
    if s.trim().is_empty() {
        return BTreeMap::new();
    }
    serde_json::from_str::<Cursor>(s)
        .map(|c| c.seen)
        .unwrap_or_default()
}

fn encode_cursor(seen: &BTreeMap<String, String>) -> String {
    serde_json::to_string(&Cursor { seen: seen.clone() }).unwrap_or_else(|_| "{}".into())
}

fn sha_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// Does the last path segment look like a non-page asset?
fn is_asset(path: &str) -> bool {
    let last = path.rsplit('/').next().unwrap_or("");
    match last.rfind('.') {
        Some(i) => {
            let ext = last[i + 1..].to_ascii_lowercase();
            ASSET_EXTS.contains(&ext.as_str())
        }
        None => false,
    }
}

/// Map a page URL to a safe markdown `external_id`, or `None` if it is an
/// asset or its path cannot be made safe (traversal, empty segments).
fn external_id(url: &Url) -> Option<String> {
    let raw = url.path();
    let trailing = raw.ends_with('/');
    let trimmed = raw.trim_matches('/');
    if trimmed.is_empty() {
        return Some("index.md".into());
    }
    let segs: Vec<&str> = trimmed.split('/').collect();
    let last = *segs.last()?;

    // Classify the last segment; drop anything that is not a page.
    let mut name = last.to_string();
    if let Some(i) = last.rfind('.') {
        let ext = last[i + 1..].to_ascii_lowercase();
        if ext == "html" || ext == "htm" {
            name.truncate(i);
        } else if ext == "md" || ext == "markdown" {
            // already a page name; `.md` is appended idempotently below
        } else {
            return None; // asset
        }
    }

    let mut clean: Vec<String> = Vec::with_capacity(segs.len() + 1);
    for s in &segs[..segs.len() - 1] {
        clean.push(sanitize_segment(s)?);
    }
    if trailing || name.is_empty() {
        // `/docs/setup/` is the setup page itself: keep the directory
        // name and land on its index.
        if !name.is_empty() {
            clean.push(sanitize_segment(&name)?);
        }
        clean.push("index".into());
    } else {
        clean.push(sanitize_segment(&name)?);
    }

    let mut id = clean.join("/");
    if !id.ends_with(".md") {
        id.push_str(".md");
    }
    Some(id)
}

/// Decode one path segment and reduce it to a node-safe name.
fn sanitize_segment(s: &str) -> Option<String> {
    let decoded = percent_decode(s);
    if decoded == "." || decoded == ".." || decoded.is_empty() {
        return None;
    }
    let cleaned: String = decoded
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '.') {
        return None;
    }
    Some(cleaned)
}

/// Minimal percent-decoding (no crate): enough for typical document paths.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Fetch a URL; `Ok(Some((final_url, html)))` for HTML, `Ok(None)` for any
/// other content type, `Err` for transport/HTTP failures.
async fn fetch_html(client: &reqwest::Client, url: &Url) -> ConnectorResult<Option<(Url, String)>> {
    let resp = client
        .get(url.as_str())
        .send()
        .await
        .map_err(|e| ConnectorError::Transport(e.to_string()))?;
    let final_url = resp.url().clone();
    if !resp.status().is_success() {
        return Err(ConnectorError::Transport(format!(
            "HTTP {} for {url}",
            resp.status()
        )));
    }
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    // Some minimal servers omit the header; treat missing as HTML, refuse
    // everything explicitly non-HTML (images, json, …).
    if !ctype.is_empty() && !ctype.starts_with("text/html") && !ctype.contains("+xml") {
        return Ok(None);
    }
    let body = resp
        .text()
        .await
        .map_err(|e| ConnectorError::Transport(e.to_string()))?;
    Ok(Some((final_url, body)))
}

/// Render a page to markdown, honoring an optional content selector so docs
/// sites can import their main column instead of nav + footer.
fn to_markdown(
    doc: &Html,
    raw: &str,
    content_selector: &Option<Selector>,
) -> ConnectorResult<String> {
    if let Some(sel) = content_selector {
        if let Some(el) = doc.select(sel).next() {
            if let Ok(md) = htmd::convert(el.inner_html()) {
                return Ok(md);
            }
        }
    }
    htmd::convert(raw).map_err(|e| ConnectorError::Transport(format!("markdown convert: {e}")))
}

#[async_trait]
impl Connector for WebConnector {
    fn name(&self) -> &'static str {
        "web"
    }

    fn validate(&self, config: &serde_json::Value) -> ConnectorResult<Capabilities> {
        let cfg = WebConfig::from(config)?;
        Ok(Capabilities {
            reports_deletes: true,
            summary: format!(
                "crawl HTML→Markdown under {} (≤{} pages, depth ≤{}, hosts {})",
                cfg.root,
                cfg.max_pages,
                cfg.max_depth,
                cfg.allowed_hosts.join(",")
            ),
        })
    }

    async fn poll(
        &self,
        config: &serde_json::Value,
        cursor: &str,
    ) -> ConnectorResult<(Vec<Item>, String)> {
        let cfg = WebConfig::from(config)?;
        let seen = parse_cursor(cursor);

        // Same-origin redirects only: capture the origin and refuse drift.
        let origin = cfg.root.host_str().unwrap_or("").to_ascii_lowercase();
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 10 {
                attempt.stop()
            } else if attempt.url().host_str().map(str::to_ascii_lowercase) == Some(origin.clone())
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        });
        let client = reqwest::Client::builder()
            .redirect(policy)
            .user_agent("vcontext-crawler/0.1 (+https://github.com/vVasile29/vContext)")
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| ConnectorError::Transport(e.to_string()))?;

        let a_sel = Selector::parse("a[href]")
            .map_err(|e| ConnectorError::Config(format!("bad link selector: {e}")))?;
        let content_selector = match &cfg.content_selector {
            Some(s) => Some(
                Selector::parse(s)
                    .map_err(|e| ConnectorError::Config(format!("bad contentSelector: {e}")))?,
            ),
            None => None,
        };

        let mut visited: HashSet<Url> = HashSet::new();
        visited.insert(cfg.root.clone());
        let mut queue: VecDeque<(Url, usize)> = VecDeque::new();
        queue.push_back((cfg.root.clone(), 0));

        let mut reached: BTreeMap<String, String> = BTreeMap::new(); // id -> sha
        let mut bodies: HashMap<String, String> = HashMap::new();
        let mut complete = true;
        let mut fetched = 0usize;

        while let Some((url, depth)) = queue.pop_front() {
            if fetched >= cfg.max_pages {
                complete = false; // truncated → do not report deletes
                break;
            }
            let (final_url, html) = match fetch_html(&client, &url).await {
                Ok(Some(v)) => v,
                Ok(None) => continue, // non-HTML resource: skip silently
                Err(_) => {
                    complete = false; // a page we could not confirm is gone
                    continue;
                }
            };
            fetched += 1;

            let doc = Html::parse_document(&html);
            let md = to_markdown(&doc, &html, &content_selector)?;
            if let Some(id) = external_id(&final_url) {
                if !reached.contains_key(&id) {
                    reached.insert(id.clone(), sha_hex(md.as_bytes()));
                    bodies.insert(id, md);
                }
            }

            if depth < cfg.max_depth {
                for el in doc.select(&a_sel) {
                    let Some(href) = el.value().attr("href") else {
                        continue;
                    };
                    let Ok(joined) = final_url.join(href) else {
                        continue;
                    };
                    if joined.scheme() != "http" && joined.scheme() != "https" {
                        continue;
                    }
                    let mut norm = joined;
                    norm.set_query(None);
                    norm.set_fragment(None);
                    if !cfg.host_allowed(norm.host_str()) || !cfg.path_allowed(norm.path()) {
                        continue;
                    }
                    if is_asset(norm.path()) {
                        continue;
                    }
                    if visited.insert(norm.clone()) {
                        queue.push_back((norm, depth + 1));
                    }
                }
            }
        }

        let mut items = Vec::new();
        for (id, sha) in &reached {
            if seen.get(id).map(String::as_str) != Some(sha.as_str()) {
                items.push(Item {
                    external_id: id.clone(),
                    body_markdown: bodies.get(id).cloned().unwrap_or_default(),
                    action: ItemAction::Upsert,
                });
            }
        }
        if complete {
            for id in seen.keys() {
                if !reached.contains_key(id) {
                    items.push(Item {
                        external_id: id.clone(),
                        body_markdown: String::new(),
                        action: ItemAction::Delete,
                    });
                }
            }
        }
        // A truncated or partially-failed crawl must not forget the pages
        // it did not reach: their fingerprints survive in the cursor so a
        // later clean crawl still sees them as unchanged (or reports their
        // removal). `reached` overrides, so confirmed content wins.
        let final_cursor = if complete {
            reached
        } else {
            let mut merged = seen.clone();
            merged.extend(reached);
            merged
        };
        Ok((items, encode_cursor(&final_cursor)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn external_ids_map_pages_and_reject_assets() {
        assert_eq!(
            external_id(&u("https://x.test/")).as_deref(),
            Some("index.md")
        );
        assert_eq!(
            external_id(&u("https://x.test/docs/setup.html")).as_deref(),
            Some("docs/setup.md")
        );
        assert_eq!(
            external_id(&u("https://x.test/docs/setup/")).as_deref(),
            Some("docs/setup/index.md")
        );
        assert_eq!(
            external_id(&u("https://x.test/blog/post")).as_deref(),
            Some("blog/post.md")
        );
        assert_eq!(external_id(&u("https://x.test/img/logo.png")), None);
        assert_eq!(external_id(&u("https://x.test/data.json")), None);
    }

    #[test]
    fn traversal_and_weird_segments_are_refused() {
        // The `url` crate resolves dot-segments per WHATWG at parse time,
        // so "%2e%2e" can never survive into the path we map from — that
        // normalization IS the traversal protection here.
        assert_eq!(u("https://x.test/%2e%2e/secret").path(), "/secret");
        assert_eq!(u("https://x.test/a/../secret").path(), "/secret");
        // defense-in-depth: even a hand-built segment cannot escape
        assert!(sanitize_segment("..").is_none());
        assert!(sanitize_segment("").is_none());
        assert!(sanitize_segment("....").is_none());
        // spaces and odd chars are folded to '-'
        assert_eq!(
            external_id(&u("https://x.test/a%20b/c%2Bd")).as_deref(),
            Some("a-b/c-d.md")
        );
    }

    #[test]
    fn private_ip_detection() {
        assert!(private_ip("127.0.0.1"));
        assert!(private_ip("10.1.2.3"));
        assert!(private_ip("192.168.0.5"));
        assert!(private_ip("::1"));
        assert!(private_ip("fc00::1"));
        assert!(!private_ip("example.com"));
        assert!(!private_ip("93.184.216.34"));
    }

    #[test]
    fn cursor_roundtrips_and_detects_change() {
        let mut seen = BTreeMap::new();
        seen.insert("index.md".to_string(), sha_hex(b"one"));
        let enc = encode_cursor(&seen);
        let back = parse_cursor(&enc);
        assert_eq!(back.get("index.md").unwrap(), &sha_hex(b"one"));
        assert_ne!(sha_hex(b"one"), sha_hex(b"two"));
        // a corrupt cursor degrades to empty (full recrawl), never panics
        assert!(parse_cursor("{not json").is_empty());
    }
}
