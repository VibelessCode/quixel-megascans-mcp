//! Decode only fields shown by megascans_search. Short-lived anonymous pages
//! may be reused by a second MCP process running as the same OS user.
use super::{request, signed_in, Cache, Record, NAME, SELLER};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant, SystemTime},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(60);
const MAX_BYTES: u64 = 128 * 1024;
const SLOTS: u8 = 64;
#[derive(Clone)]
struct Hit {
    until: Instant,
    view: Value,
}
static SEARCH: LazyLock<Cache<Hit>> = LazyLock::new(|| Cache::new(64, TTL.as_secs(), 64));

// This is also the disk allowlist. Do not deserialize descriptions, thumbnails,
// facets, links to the next query or arbitrary seller fields.
#[derive(Deserialize, Serialize)]
struct Page {
    results: Vec<Listing>,
    cursors: Cursor,
}
#[derive(Deserialize, Serialize)]
struct Cursor {
    next: Option<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Listing {
    uid: String,
    title: String,
    fab_url: String,
    user: Seller,
    is_free: Option<bool>,
    is_mature: Option<bool>,
    available_in_europe: Option<bool>,
    product_type: Option<String>,
    category: Option<Category>,
    ratings: Option<Ratings>,
    #[serde(default)]
    asset_formats: Option<Vec<Format>>,
}
#[derive(Deserialize, Serialize)]
struct Seller {
    #[serde(rename = "sellerId")]
    id: String,
}
#[derive(Deserialize, Serialize)]
struct Category {
    slug: Option<String>,
}
#[derive(Deserialize, Serialize)]
struct Ratings {
    total: Option<u64>,
    #[serde(rename = "averageRating")]
    average: Option<Number>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Format {
    asset_format_type: Code,
    file_sizes_range: Option<Sizes>,
}
#[derive(Deserialize, Serialize)]
struct Code {
    code: String,
}
#[derive(Deserialize, Serialize)]
struct Sizes {
    lower: Option<u64>,
    upper: Option<u64>,
}

impl Listing {
    fn view(self) -> Value {
        let formats: Map<String, Value> = self
            .asset_formats
            .into_iter()
            .flatten()
            .map(|f| {
                let sizes = f
                    .file_sizes_range
                    .map(|r| json!([r.lower, r.upper]))
                    .unwrap_or(Value::Null);
                (f.asset_format_type.code, sizes)
            })
            .collect();
        let mut row = json!({"uid":self.uid,"title":self.title,"fabUrl":self.fab_url,
            "isFree":self.is_free,"isMature":self.is_mature,"availableInEurope":self.available_in_europe,
            "category":self.category.and_then(|v|v.slug),"type":self.product_type.as_deref().unwrap_or("bundle")});
        row["formats"] = Value::Object(formats);
        if let Some(r) = self.ratings.filter(|r| r.total.unwrap_or_default() > 0) {
            row["reviews"] = json!(r.total);
            row["rating"] = json!(r.average);
        }
        row
    }
}
impl Page {
    fn hit(self, until: Instant) -> Hit {
        let mut view = json!({"seller":NAME,"next_cursor":self.cursors.next});
        view["results"] = Value::Array(self.results.into_iter().map(Listing::view).collect());
        Hit { until, view }
    }
    fn safe_to_store(&self) -> bool {
        self.results.len() <= 24
            && self.results.iter().all(|v| {
                v.user.id == SELLER
                    && Uuid::parse_str(&v.uid).is_ok()
                    && v.fab_url.strip_prefix("https://www.fab.com/listings/") == Some(&v.uid)
            })
    }
}

fn ordinary(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    !meta.is_symlink()
}
fn user_dir() -> Option<PathBuf> {
    let home = std::env::home_dir()?;
    let base = if cfg!(windows) {
        home.join("AppData").join("Local")
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Caches")
    } else {
        home.join(".cache")
    };
    let meta = base.symlink_metadata().ok()?;
    if !ordinary(&meta) || !meta.is_dir() {
        return None;
    }
    Some(base.join("QuixelMegascansMCP-search-v1"))
}
fn checked_dir(dir: &Path, create: bool) -> io::Result<()> {
    if create && !dir.exists() {
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        if let Err(e) = builder.create(dir) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
    }
    let meta = dir.symlink_metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    if !ordinary(&meta) || !meta.is_dir() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

// Direct-mapped slots cap storage at 8 MiB without a shared index or locking.
// A collision is a miss, never a match without the full SHA-256 key.
struct Slot {
    path: PathBuf,
    key: String,
}
#[derive(Deserialize, Serialize)]
struct Snapshot {
    key: String,
    started: SystemTime,
    page: Page,
}
impl Slot {
    fn new(dir: &Path, key: &str) -> Self {
        let slot = u8::from_str_radix(&key[..2], 16).unwrap() % SLOTS;
        Self {
            path: dir.join(format!("{slot:02x}.json")),
            key: key.to_owned(),
        }
    }
    fn load(&self) -> Option<Hit> {
        checked_dir(self.path.parent()?, false).ok()?;
        let meta = self.path.symlink_metadata().ok()?;
        if !meta.is_file() || !ordinary(&meta) || meta.len() > MAX_BYTES {
            return None;
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        fs::File::open(&self.path)
            .ok()?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        let record: Snapshot = serde_json::from_slice(&bytes).ok()?;
        if record.key != self.key || !record.page.safe_to_store() {
            return None;
        }
        let now = Instant::now();
        let left = TTL.checked_sub(record.started.elapsed().ok()?)?;
        if left.is_zero() {
            return None;
        }
        Some(record.page.hit(now + left))
    }
    fn save(&self, record: &Snapshot) -> io::Result<()> {
        let bytes = serde_json::to_vec(record)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Ok(());
        }
        let dir = self.path.parent().unwrap();
        checked_dir(dir, true)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&bytes)?;
        tmp.persist(&self.path)?;
        // Opportunistically remove expired slots, even if their key never recurs.
        for ent in fs::read_dir(dir)?.flatten() {
            let name = ent.file_name();
            if !name
                .to_str()
                .and_then(|s| s.strip_suffix(".json"))
                .is_some_and(|s| s.len() == 2 && u8::from_str_radix(s, 16).is_ok_and(|n| n < SLOTS))
            {
                continue;
            }
            if let Ok(meta) = ent.metadata() {
                if meta.is_file()
                    && ordinary(&meta)
                    && meta
                        .modified()
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age >= TTL)
                {
                    let _ = fs::remove_file(ent.path());
                }
            }
        }
        Ok(())
    }
}

pub(super) fn find(params: &[(&str, String)], refresh: bool) -> Record {
    static DIR: LazyLock<Option<PathBuf>> = LazyLock::new(user_dir);
    cached(
        &SEARCH,
        params,
        refresh,
        signed_in(),
        || DIR.as_deref(),
        || request("listings/search", params),
    )
}
fn cached<'a>(
    memory: &Cache<Hit>,
    params: &[(&str, String)],
    refresh: bool,
    authenticated: bool,
    user_cache: impl FnOnce() -> Option<&'a Path>,
    fetch: impl FnOnce() -> Result<Page, String>,
) -> Record {
    let mut hash = Sha256::new();
    hash.update([u8::from(authenticated)]);
    serde_json::to_writer(&mut hash, params).map_err(|_| "Invalid search parameters.")?;
    let key = format!("{:x}", hash.finalize());
    let hit = memory.get_if(
        key.clone(),
        refresh,
        |entry| entry.until > Instant::now(),
        || {
            let slot = if authenticated {
                None
            } else {
                user_cache().map(|dir| Slot::new(dir, &key))
            };
            if !refresh {
                if let Some(hit) = slot.as_ref().and_then(Slot::load) {
                    return Ok(hit);
                }
            }
            let until = Instant::now() + TTL;
            let started = SystemTime::now();
            let mut page = fetch()?;
            page.results.retain(|v| v.user.id == SELLER);
            let record = Snapshot { key, started, page };
            if let Some(slot) = slot.filter(|_| record.page.safe_to_store()) {
                let _ = slot.save(&record);
            }
            Ok(record.page.hit(until))
        },
        |_| 1,
    )?;
    Ok(hit.view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample(title: &str) -> Value {
        json!({"uid":"66f241e5-43fa-47c0-a475-07b2d1391f7e","title":title,
            "fabUrl":"https://www.fab.com/listings/66f241e5-43fa-47c0-a475-07b2d1391f7e",
            "user":{"sellerId":SELLER,"displayName":"excluded bio"},
            "productType":"3d-model","category":{"slug":"rocks"},
            "ratings":{"total":1,"averageRating":5.0},
            "assetFormats":[{"assetFormatType":{"code":"fbx"},"fileSizesRange":{"lower":1,"upper":9}}],
            "isFree":true,"isMature":false,"availableInEurope":true,
            "description":"excluded prose","thumbnails":[{"url":"excluded link"}]})
    }
    fn page(title: &str) -> Result<Page, String> {
        let mut foreign = sample("other seller");
        foreign["user"]["sellerId"] = json!("foreign");
        serde_json::from_value(
            json!({"results":[sample(title),foreign],"cursors":{"next":"bz00"},
            "next":"https://www.fab.com/p/agents/listings/search?q=private"}),
        )
        .map_err(|e| e.to_string())
    }
    fn memory() -> Cache<Hit> {
        Cache::new(64, 60, 64)
    }

    #[test]
    fn anonymous_reopen_refresh_and_sign_in_isolation() {
        let tmp = tempdir().unwrap();
        let user = tmp.path().join("cache");
        let args = [("q", "private".to_string())];
        let dir = || Some(user.as_path());
        let fail = || panic!("unexpected network");
        let old = cached(&memory(), &args, false, false, dir, || page("Stone")).unwrap();
        assert_eq!(old["next_cursor"], "bz00");
        assert_eq!(
            old["results"],
            json!([super::super::summary(&sample("Stone"), false)])
        );
        let path = fs::read_dir(&user).unwrap().next().unwrap().unwrap().path();
        let bytes = fs::read_to_string(&path).unwrap();
        for text in ["private", "excluded", "foreign", "other seller"] {
            assert!(!bytes.contains(text))
        }
        let another = memory();
        assert_eq!(
            cached(&another, &args, false, false, dir, fail).unwrap(),
            old
        );
        let signed = cached(
            &another,
            &args,
            false,
            true,
            || panic!("unexpected disk access"),
            || page("Account"),
        )
        .unwrap();
        assert_eq!(signed["results"][0]["title"], "Account");
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
        let fresh = cached(&another, &args, true, false, dir, || page("New")).unwrap();
        assert_eq!(fresh["results"][0]["title"], "New");
        assert_eq!(
            cached(&memory(), &args, false, false, dir, fail).unwrap(),
            fresh
        );
        let user2 = tmp.path().join("other");
        let isolated = cached(
            &memory(),
            &args,
            false,
            false,
            || Some(&user2),
            || page("Other"),
        )
        .unwrap();
        assert_eq!(isolated["results"][0]["title"], "Other");
    }

    #[test]
    fn elapsed_time_is_never_reset_and_corrupt_or_oversize_slots_miss() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("cache");
        let key = "00".repeat(32);
        let slot = Slot::new(&dir, &key);
        let mut entry = Snapshot {
            key,
            started: SystemTime::now() - Duration::from_secs(52),
            page: page("Rock").unwrap(),
        };
        entry.page.results.truncate(1);
        slot.save(&entry).unwrap();
        assert!(
            slot.load()
                .unwrap()
                .until
                .saturating_duration_since(Instant::now())
                < Duration::from_secs(9)
        );
        let collision = Slot::new(&dir, &"40".repeat(32));
        assert_eq!(slot.path, collision.path);
        assert!(collision.load().is_none());
        for started in [SystemTime::now() - TTL, SystemTime::now() + TTL] {
            entry.started = started;
            slot.save(&entry).unwrap();
            assert!(slot.load().is_none())
        }
        entry.started = SystemTime::now();
        entry.page.results[0].user.id = "elsewhere".into();
        slot.save(&entry).unwrap();
        assert!(slot.load().is_none());
        fs::write(&slot.path, b"corrupt").unwrap();
        assert!(slot.load().is_none());
        fs::write(&slot.path, vec![0; MAX_BYTES as usize + 1]).unwrap();
        assert!(slot.load().is_none());
    }
    #[test]
    fn errors_never_enter_either_cache() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("cache");
        let mem = memory();
        let args = [("q", "stone".to_string())];
        assert!(cached(
            &mem,
            &args,
            false,
            false,
            || Some(&dir),
            || Err("unavailable".into())
        )
        .is_err());
        assert!(!dir.exists());
        assert!(cached(&mem, &args, false, false, || Some(&dir), || page("Rock")).is_ok());
        assert!(serde_json::from_str::<Page>(r#"{"detail":"unavailable"}"#).is_err());
    }
}
