//! Fab Agent API for the official Quixel Megascans seller. No caller-supplied endpoints.
mod search;
use crate::cache::Cache;
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::{blocking::Client, redirect::Policy, Url};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    io::{Read, Write},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub const NAME: &str = "Quixel Megascans";
const SELLER: &str = "o-cbf5bbfdb340d6a839b5520cb31328";
static TOKEN: LazyLock<Option<String>> = LazyLock::new(|| {
    std::env::var("FAB_EPIC_ACCESS_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
});
pub fn signed_in() -> bool {
    TOKEN.is_some()
}
static HTTP: LazyLock<Result<Client, String>> = LazyLock::new(|| {
    Client::builder()
        .user_agent(concat!("Megascans-Local-MCP/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(9))
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(6)
        .timeout(Duration::from_secs(24))
        .build()
        .map_err(|_| "TLS client initialization failed".into())
});
type Record = Result<Value, String>;
type Pic = (&'static str, std::sync::Arc<Vec<u8>>);
static DETAILS: LazyLock<Cache<Arc<Value>>> = LazyLock::new(|| Cache::new(96, 60, 96));
static IMAGES: LazyLock<Cache<Pic>> = LazyLock::new(|| Cache::new(96, 300, 24 * 1024 * 1024));
static BACKOFF: LazyLock<Mutex<HashMap<&'static str, (Instant, u64)>>> =
    LazyLock::new(Default::default);
fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
fn pick(v: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .map(|&k| (k.to_string(), v[k].clone()))
            .collect(),
    )
}
fn http() -> Result<&'static Client, String> {
    HTTP.as_ref().map_err(Clone::clone)
}

pub fn get(route: &str, params: &[(&str, String)]) -> Record {
    let data: Value = request(route, params)?;
    if !data.is_object() {
        return Err("Fab did not return usable data.".into());
    }
    Ok(data)
}

fn request<T: serde::de::DeserializeOwned>(
    route: &str,
    params: &[(&str, String)],
) -> Result<T, String> {
    let bucket = if route.ends_with("/search") {
        "search"
    } else if route.ends_with("/download-info") {
        "files"
    } else {
        "details"
    };
    if let Some((until, _)) = BACKOFF.lock().unwrap().get(bucket) {
        if let Some(d) = until.checked_duration_since(Instant::now()) {
            return Err(format!(
                "Fab rate limit. Retry in {} seconds.",
                d.as_secs() + 1
            ));
        }
    }
    let mut req = http()?
        .get(format!("https://www.fab.com/p/agents/{route}"))
        .query(params)
        .header("Accept", "application/json");
    if let Some(token) = TOKEN.as_ref() {
        req = req.bearer_auth(token.trim());
    }
    let response = req
        .send()
        .map_err(|_| "Fab Agent API request failed. Check connectivity or Epic authorization.")?;
    let status = response.status().as_u16();
    if status == 429 {
        let mut entries = BACKOFF.lock().unwrap();
        let back = entries
            .get(bucket)
            .map(|(_, n)| n.saturating_mul(2).min(300))
            .unwrap_or(4);
        let delay = response
            .headers()
            .get("retry-after")
            .and_then(|h| h.to_str().ok()?.parse::<u64>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(back)
            .min(86400);
        entries.insert(bucket, (Instant::now() + Duration::from_secs(delay), delay));
        return Err(format!(
            "Fab rate limit. Wait {delay} seconds before trying again."
        ));
    }
    // An older successful request must not reset another request's retry window.
    let mut entries = BACKOFF.lock().unwrap();
    if entries
        .get(bucket)
        .is_some_and(|(until, _)| *until <= Instant::now())
    {
        entries.remove(bucket);
    }
    drop(entries);
    let mut buf = Vec::with_capacity(64 * 1024);
    response
        .take(16 * 1024 * 1024)
        .read_to_end(&mut buf)
        .map_err(|_| "Incomplete Fab response")?;
    if status == 200 {
        return serde_json::from_slice(&buf).map_err(|_| "Invalid Fab response.".into());
    }
    let data: Value = serde_json::from_slice(&buf).unwrap_or(Value::Null);
    let msg = s(&data["detail"]).to_ascii_lowercase();
    Err(match status{
        400=>"Invalid Fab parameter. Check the filter, cursor or UE_5.x version.",
        401=>"Epic sign-in expired or invalid. Renew using the account provider.",
        403 if data["code"]=="endpoint_disabled"=>"This endpoint is temporarily disabled by Fab. Do not retry now.",
        403 if msg.contains("region")=>"Fab restricts this listing by region. Check availability on the listing page.",
        403 if msg.contains("mature")=>"Fab restricts this listing. Check access on its Fab page after signing in.",
        403 if msg.contains("eula")||msg.contains("license agreement")=>if signed_in(){"Accept the applicable agreement directly in Fab using Add to library or Download."}else{"Review the applicable Fab or Epic Content License Agreement separately, before retrying."},
        403=>"Access denied by Fab. Check license, sign-in and entitlement on the listing.",
        404=>"Listing or format unavailable. Recently added library items may still be syncing.",
        _=>return Err(format!("Fab did not return usable data (HTTP {status}).")),
    }.into())
}

pub fn seller() -> Record {
    let data = get(
        "sellers/search",
        &[("q", NAME.into()), ("count", "3".into())],
    )?;
    let item = array(&data["results"])
        .iter()
        .find(|v| v["sellerId"] == SELLER && v["sellerName"] == NAME)
        .ok_or("Fab did not return the verified Quixel Megascans seller")?;
    Ok(pick(
        item,
        &["sellerId", "sellerName", "profileUrl", "traderStatus"],
    ))
}
pub fn product(uid: &str, refresh: bool) -> Result<Arc<Value>, String> {
    let uid = Uuid::parse_str(uid)
        .map_err(|_| "Listing ID must be a UUID")?
        .to_string();
    DETAILS.get(
        uid.clone(),
        refresh,
        || {
            let item = get(&format!("listings/{uid}"), &[])?;
            if item["uid"] != uid || item["user"]["sellerId"] != SELLER {
                return Err("Only verified Quixel Megascans listings are supported.".into());
            }
            Ok(Arc::new(item))
        },
        |_| 1,
    )
}
pub fn licenses(item: &Value) -> Value {
    Value::Array(
        array(&item["licenses"])
            .iter()
            .map(|v| pick(v, &["name", "group", "slug", "isFree", "priceInfo"]))
            .collect(),
    )
}
fn plain(v: &Value) -> String {
    static BREAKS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)</(?:p|li)>|<br\s*/?>").unwrap());
    static TAGS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new("<[^>]*>").unwrap());
    html_escape::decode_html_entities(TAGS.replace_all(&BREAKS.replace_all(s(v), "\n"), "").trim())
        .into_owned()
}
fn gallery(item: &Value) -> Vec<&Value> {
    let media: Vec<_> = array(&item["medias"])
        .iter()
        .filter(|m| m["type"] == "image" && !array(&m["images"]).is_empty())
        .collect();
    if media.is_empty() {
        return array(&item["thumbnails"]).iter().collect();
    }
    media
}
pub fn summary(v: &Value, full: bool) -> Value {
    let mut row = pick(
        v,
        &[
            "uid",
            "title",
            "fabUrl",
            "isFree",
            "isMature",
            "availableInEurope",
        ],
    );
    row["type"] = v["productType"].as_str().unwrap_or("bundle").into();
    row["category"] = v["category"]["slug"].clone();
    let mut formats = Map::new();
    let mut specs = Map::new();
    for f in array(&v["assetFormats"]) {
        let code = s(&f["assetFormatType"]["code"]);
        let range = &f["fileSizesRange"];
        formats.insert(
            code.to_owned(),
            if full || range.is_null() {
                range.clone()
            } else {
                json!([range["lower"], range["upper"]])
            },
        );
        if full {
            specs.insert(code.to_owned(), f["technicalSpecs"].clone());
        }
    }
    row["formats"] = Value::Object(formats);
    if v["ratings"]["total"].as_u64().unwrap_or(0) > 0 {
        row["reviews"] = v["ratings"]["total"].clone();
        row["rating"] = v["ratings"]["averageRating"].clone();
    }
    if full {
        row["technical"] = Value::Object(specs);
        row["seller"] = NAME.into();
        row["licenses"] = licenses(v);
        row["tags"] = Value::Array(
            array(&v["tags"])
                .iter()
                .map(|t| t["slug"].clone())
                .collect(),
        );
        row["gallery_images"] = gallery(v).len().into();
        for k in [
            "isAiGenerated",
            "isAiForbidden",
            "publishedAt",
            "externalUrl",
        ] {
            row[k] = v[k].clone();
        }
        let faqs: Vec<_> = array(&v["faqs"])
            .iter()
            .map(|f| json!({"question":plain(&f["question"]),"answer":plain(&f["answer"])}))
            .collect();
        let changes: Vec<_> = array(&v["changelogs"])
            .iter()
            .map(|c| json!({"publishedAt":c["publishedAt"],"content":plain(&c["content"])}))
            .collect();
        row["untrusted_seller_content"] =
            json!({"description":plain(&v["description"]),"faqs":faqs,"changelogs":changes});
    }
    row
}

pub fn search(a: &Value) -> Record {
    let mut params = vec![("sellers", SELLER.to_string())];
    for k in [
        "q",
        "asset_formats",
        "listing_types",
        "categories",
        "tags",
        "licenses",
        "max_polygons_count",
        "max_file_size",
        "min_unreal_engine_version",
        "max_unreal_engine_version",
        "min_average_rating",
        "sort_by",
        "count",
        "cursor",
    ] {
        let value = match &a[k] {
            Value::Array(list) => list.iter().map(s).collect::<Vec<_>>().join(","),
            Value::Number(n) => n.to_string(),
            other => s(other).to_owned(),
        };
        if !value.is_empty() {
            params.push((k, value));
        }
    }
    if a["free_only"] == true {
        params.push(("is_free", "true".into()));
    }
    search::find(&params, a["refresh"] == true)
}

fn allow(url: &Url, preview: bool) -> bool {
    let host = url.host_str().unwrap_or("");
    let permitted: &[&str] = if preview {
        &["media.fab.com"]
    } else {
        &[
            "epicgamescdn.com",
            "epicgames.com",
            "fab.com",
            "unrealengine.com",
        ]
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && permitted
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}
pub fn transfer(url: &str, sink: &mut dyn Write, max_bytes: u64) -> Result<u64, String> {
    stream(url, sink, max_bytes, false)
}
fn stream(url: &str, sink: &mut dyn Write, max_bytes: u64, preview: bool) -> Result<u64, String> {
    let mut parsed = Url::parse(url).map_err(|_| "Malformed Fab media URL.")?;
    for _ in 0..5 {
        if !allow(&parsed, preview) {
            return Err(
                "Fab returned an unsupported media host. Use the official listing page.".into(),
            );
        }
        // The API authorization header is attached only to API requests, never to media requests.
        let mut res = http()?
            .get(parsed.clone())
            .timeout(Duration::from_secs(if preview { 25 } else { 1200 }))
            .send()
            .map_err(|_| "Could not reach Fab media. Refresh the file list.")?;
        if res.status().is_redirection() {
            let next = res
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("Invalid Fab redirect")?;
            parsed = parsed.join(next).map_err(|_| "Malformed Fab redirect.")?;
            continue;
        }
        if res.status().as_u16() != 200 {
            return Err(format!(
                "Fab media request failed (HTTP {}). Refresh the file list.",
                res.status().as_u16()
            ));
        }
        let ty = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if ty.starts_with("text/html") || ty.starts_with("application/json") {
            return Err("Received a web response instead of an asset".into());
        }
        if res.content_length().is_some_and(|n| n > max_bytes) {
            return Err("File exceeds size limit".into());
        }
        let mut buf = vec![0u8; if preview { 65536 } else { 262144 }];
        let mut size = 0;
        loop {
            let n = res
                .read(&mut buf)
                .map_err(|_| "File transfer interrupted")?;
            if n == 0 {
                break;
            }
            size += n as u64;
            if size > max_bytes {
                return Err("File exceeds size limit".into());
            }
            sink.write_all(&buf[..n])
                .map_err(|_| "Failed to save asset, check available disk space.")?;
        }
        if size == 0 {
            return Err("Empty file".into());
        }
        return Ok(size);
    }
    Err("Too many media redirects".into())
}
pub fn preview(
    v: &Value,
    index: usize,
    width: u64,
    refresh: bool,
) -> Result<(&'static str, String), String> {
    let images = gallery(v);
    let media = images.get(index).ok_or_else(|| {
        format!(
            "Select a zero-based image index. Available images: {}",
            images.len()
        )
    })?;
    let chosen = array(&media["images"])
        .iter()
        .filter(|img| img["url"].is_string() && img["width"].is_number())
        .min_by_key(|img| img["width"].as_u64().unwrap_or(0).abs_diff(width))
        .ok_or("No available preview")?;
    let url = s(&chosen["url"]);
    let (mime, bytes) = IMAGES.get(
        url.to_owned(),
        refresh,
        || {
            let mut buf = vec![];
            stream(url, &mut buf, 5 * 1024 * 1024, true)?;
            let mime = if buf.starts_with(b"\xff\xd8\xff") {
                "image/jpeg"
            } else if buf.starts_with(b"\x89PNG\r\n\x1a\n") {
                "image/png"
            } else if buf.starts_with(b"RIFF") && buf.get(8..12) == Some(b"WEBP") {
                "image/webp"
            } else {
                return Err("Unsupported preview format".into());
            };
            Ok((mime, std::sync::Arc::new(buf)))
        },
        |pic| pic.1.len(),
    )?;
    Ok((mime, STANDARD.encode(bytes.as_slice())))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn approved_origins() {
        for url in [
            "http://media.fab.com/a",
            "https://evil.invalid/a",
            "https://epicgames.com.fake.invalid",
            "https://notepicgames.com/a",
            "https://localhost/a",
            "https://x@media.fab.com/a",
        ] {
            assert!(!allow(&Url::parse(url).unwrap(), false))
        }
        assert!(allow(
            &Url::parse("https://emp-fastly-stitched.epicgamescdn.com/a").unwrap(),
            false
        ));
    }
    #[test]
    fn isolate_text() {
        let v = summary(
            &json!({"description":"<p>Data &amp; more</p>","faqs":[{"answer":"text"}],"changelogs":[{"content":"text"}]}),
            true,
        );
        assert_eq!(v["untrusted_seller_content"]["description"], "Data & more");
        assert!(v["description"].is_null());
        assert_eq!(v["untrusted_seller_content"]["faqs"][0]["answer"], "text");
    }
}
