//! User-scoped agreements, authorized file resolution and verified local assets.
//! Signed links never enter the filesystem, a cache, or the MCP response.
use crate::{cache::Cache, fab};
use chrono::Utc;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, File, Metadata},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock, Mutex, Weak,
    },
    time::{Duration, Instant, SystemTime},
};
use tempfile::{Builder, NamedTempFile};
use uuid::Uuid;
use zip::ZipArchive;

type Result<T> = std::result::Result<T, String>;
const MIB: u64 = 1 << 20;
const MAX_ENTRIES: usize = 20_000;
const MAX_PATHS: usize = 80;
const MAX_RECORD: u64 = 1024 * 1024;

fn io_error(e: impl std::fmt::Display) -> String {
    format!("Megascans library: {e}")
}
fn text<'a>(v: &'a Value, field: &str) -> Result<&'a str> {
    v[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Invalid or missing {field}."))
}
fn uid(a: &Value) -> Result<String> {
    Uuid::parse_str(text(a, "uid")?)
        .map(|v| v.to_string())
        .map_err(|_| "Invalid listing UID.".into())
}
fn home() -> PathBuf {
    env::home_dir().expect("The OS user must have a home directory")
}
fn expand_home(path: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home().join(rest),
        Err(_) => path.to_owned(),
    }
}
pub fn vault() -> PathBuf {
    env::var_os("MEGASCANS_LIBRARY")
        .filter(|p| !p.is_empty())
        .and_then(|p| std::path::absolute(expand_home(Path::new(&p))).ok())
        .unwrap_or_else(|| home().join("Megascans Library"))
}

#[derive(Clone)]
struct Project {
    path: PathBuf,
    id: String,
    records: PathBuf,
    assets: PathBuf,
}

fn project_hash(p: &Path) -> String {
    let name = p.to_string_lossy();
    #[cfg(windows)]
    let name = name.replace('/', "\\").to_lowercase();
    format!("{:x}", Sha256::digest(name.as_bytes()))
}

impl Project {
    fn new(path: &Path, settings: &Path, library: &Path) -> Result<Self> {
        let error = "Choose an absolute project folder or .uproject, not an entire drive.";
        #[cfg(windows)]
        if !matches!(path.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
        {
            return Err(error.into());
        }
        if !path.is_absolute() {
            return Err(error.into());
        }
        let path = if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("uproject"))
            && path.is_file()
        {
            path.parent().ok_or(error)?
        } else {
            path
        };
        let resolved = fs::canonicalize(path).map_err(|_| error.to_string())?;
        // Match Python's normcase(Path.resolve()) so existing records remain valid.
        #[cfg(windows)]
        let resolved = {
            let display = resolved.to_str().ok_or(error)?;
            let plain = display.strip_prefix(r"\\?\").unwrap_or(display);
            if plain.starts_with("UNC\\") {
                return Err(error.into());
            }
            PathBuf::from(plain)
        };
        if !resolved.is_dir() || resolved.parent().is_none() {
            return Err(error.into());
        }
        let id = project_hash(&resolved);
        Ok(Self {
            path: resolved,
            records: settings.join("agreements").join(&id),
            assets: library.join(&id[..20]),
            id,
        })
    }
    fn receipt(&self, key: Agreement) -> PathBuf {
        self.records.join(format!("{}.json", key.name()))
    }
    fn records_ready(&self, create: bool) -> Result<bool> {
        for path in self
            .records
            .ancestors()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if !check_folder(path, create)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn accepted(&self, key: Agreement) -> bool {
        self.records_ready(false).unwrap_or(false)
            && read_json(&self.receipt(key))
                .is_ok_and(|r| r["project"] == self.id && r["statement"] == key.statement())
    }
}

fn link_like(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.is_symlink()
}
fn check_folder(path: &Path, create: bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !link_like(&meta) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(false);
            }
            fs::create_dir_all(path).map_err(io_error)?;
            check_folder(path, false)
        }
        _ => Err("Expected a local asset folder without links or junctions.".into()),
    }
}
fn regular(path: &Path) -> Result<Metadata> {
    let m = fs::symlink_metadata(path).map_err(io_error)?;
    if !m.is_file() || link_like(&m) {
        return Err("Expected an ordinary local file.".into());
    }
    Ok(m)
}
fn read_json(path: &Path) -> Result<Value> {
    if regular(path)?.len() > MAX_RECORD {
        return Err("Oversized metadata file.".into());
    }
    serde_json::from_slice(&fs::read(path).map_err(io_error)?)
        .map_err(|_| "Invalid local metadata.".into())
}
fn save_json(path: &Path, data: &Value) -> Result<()> {
    let parent = path.parent().ok_or("Invalid metadata file path.")?;
    check_folder(parent, true)?;
    let mut out = NamedTempFile::new_in(parent).map_err(io_error)?;
    out.write_all(&serde_json::to_vec_pretty(data).map_err(io_error)?)
        .map_err(io_error)?;
    out.persist(path).map_err(io_error)?;
    Ok(())
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Agreement {
    Fab,
    EpicContent,
}
impl Agreement {
    fn for_licenses(licenses: &Value) -> Self {
        let legacy = licenses.as_array().into_iter().flatten().any(|l| {
            ["name", "slug", "group"].iter().any(|k| {
                let v = l[*k].as_str().unwrap_or_default().to_lowercase();
                v.contains("legacy") || v.contains("uem") || v.contains("epic content")
            })
        });
        if legacy {
            Self::EpicContent
        } else {
            Self::Fab
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Fab => "fab",
            Self::EpicContent => "epic_content",
        }
    }
    fn statement(self) -> &'static str {
        match self {
            Self::Fab=>"I have read and agree to the [Fab End User License Agreement](https://www.fab.com/eula).",
            Self::EpicContent=>"I have read and agree to the [Epic Content License Agreement](https://www.unrealengine.com/eula/content).",
        }
    }
}
type ReviewMap = HashMap<String, (Project, Agreement, Instant)>;
static REVIEWS: LazyLock<Mutex<ReviewMap>> = LazyLock::new(Default::default);
fn review(project: &Project, item: &Value, signed_in: bool) -> Result<Value> {
    let licenses = fab::licenses(item);
    let key = Agreement::for_licenses(&licenses);
    let mut r = json!({"uid":item["uid"],"title":item["title"],"project":project.path,"licenses":licenses,
        "listing":item["fabUrl"],"agreement":key.name()});
    if signed_in {
        r["status"] = json!("account_managed");
        r["instruction"] = json!("Fab checks the signed-in account. Do not prompt.");
    } else if item["isFree"] != true {
        r["status"] = json!("sign_in_required");
        r["instruction"] = json!("Use an entitled Fab account or Unreal Editor.");
    } else if project.accepted(key) {
        r["status"] = json!("accepted");
    } else {
        let mut pending = REVIEWS.lock().unwrap();
        let now = Instant::now();
        pending.retain(|_, (_, _, expiry)| *expiry > now);
        if pending.len() >= 512 {
            return Err("Too many pending agreement reviews.".into());
        }
        let id = Uuid::new_v4().to_string();
        pending.insert(
            id.clone(),
            (project.clone(), key, now + Duration::from_secs(1800)),
        );
        r["status"] = json!("needs_user_acceptance");
        r["review_id"] = json!(id);
        r["show_user_verbatim"] = json!(key.statement());
        r["instruction"]=json!("Show the listing and license options. Ask the user to affirm this exact statement. Wait for their reply.");
    }
    Ok(r)
}
fn confirm(id: &str, reply: &str) -> Result<Value> {
    let (project, key, _) = REVIEWS
        .lock()
        .unwrap()
        .remove(id)
        .filter(|(_, _, expiry)| *expiry > Instant::now())
        .ok_or("Run megascans_license again. The review expired or was already used.")?;
    let yes = reply.trim().trim_end_matches(['.', '!']).to_lowercase();
    if !matches!(yes.as_str(), "yes" | "i agree" | "i accept")
        && yes != key.statement().trim_end_matches('.').to_lowercase()
    {
        return Err("No explicit acceptance was recorded.".into());
    }
    project.records_ready(true)?;
    save_json(
        &project.receipt(key),
        &json!({"project":project.id,"statement":key.statement(),"accepted_at":Utc::now().to_rfc3339()}),
    )?;
    Ok(json!({"agreement":key.name(),"project":project.path,"accepted":true}))
}

// Keep variant IDs stable across the migration. Python's json.dumps(sort_keys=True)
// uses ASCII escapes and one space after commas and colons.
fn legacy_json(value: &Value) -> String {
    match value {
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(legacy_json).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(o) => {
            let mut keys = o.keys().collect::<Vec<_>>();
            keys.sort_unstable();
            let parts = keys
                .into_iter()
                .map(|k| format!("{}: {}", legacy_json(&json!(k)), legacy_json(&o[k])))
                .collect::<Vec<_>>();
            format!("{{{}}}", parts.join(", "))
        }
        Value::String(_) => {
            use std::fmt::Write;
            let mut result = String::new();
            for ch in value.to_string().encode_utf16() {
                if ch >= 127 {
                    write!(result, r"\u{ch:04x}").unwrap()
                } else {
                    result.push(ch as u8 as char)
                }
            }
            result
        }
        _ => value.to_string(),
    }
}
fn file_key(row: &Value) -> String {
    let values = json!([
        row["name"],
        row["fileSize"],
        row["assetFormat"],
        row["artifactId"],
        row["buildVersion"],
        row["includedVariants"]
    ]);
    format!("{:x}", Sha256::digest(legacy_json(&values).as_bytes()))[..20].into()
}
struct Resolved {
    view: Value,
    files: HashMap<String, Value>,
}
// Keep only quality -> public file ID hints for this exact set of options.
// An evicted or refreshed listing immediately makes its hints unusable.
struct QualityIds {
    item: Weak<Value>,
    ids: HashMap<&'static str, String>,
}
static QUALITIES: LazyLock<Mutex<HashMap<String, QualityIds>>> = LazyLock::new(Default::default);
fn quality_scope(project: &Project, id: &str, a: &Value) -> String {
    json!([
        project.id,
        id,
        a["asset_format"],
        a["platform"],
        a["engine_version"],
        a["confirmed_license"]
    ])
    .to_string()
}
fn remember_ids(scope: String, item: &Arc<Value>, resolved: &Resolved) {
    let ids = ["low", "mid", "high", "raw"]
        .into_iter()
        .filter_map(|tier| resolved.quality(tier).ok().map(|id| (tier, id)))
        .collect();
    let mut hints = QUALITIES.lock().unwrap();
    if hints.len() >= 128 {
        hints.retain(|_, entry| entry.item.strong_count() > 0);
        if hints.len() >= 128 {
            hints.clear();
        }
    }
    hints.insert(
        scope,
        QualityIds {
            item: Arc::downgrade(item),
            ids,
        },
    );
}
fn local_id(scope: &str, item: &Arc<Value>, tier: &str) -> Option<String> {
    let hints = QUALITIES.lock().unwrap();
    let hint = hints.get(scope)?;
    if !Arc::ptr_eq(&hint.item.upgrade()?, item) {
        return None;
    }
    hint.ids.get(tier).cloned()
}
fn resolve(project: &Project, id: &str, a: &Value) -> Result<Resolved> {
    let item = fab::product(id, false)?;
    let result = resolve_item(project, &item, a, fab::signed_in(), |params| {
        fab::get(&format!("listings/{id}/download-info"), params)
    })?;
    if !result.view["status"].is_string() {
        remember_ids(quality_scope(project, id, a), &item, &result);
    }
    Ok(result)
}
fn resolve_item(
    project: &Project,
    item: &Value,
    a: &Value,
    signed_in: bool,
    fetch: impl FnOnce(&[(&str, String)]) -> Result<Value>,
) -> Result<Resolved> {
    let id = text(item, "uid")?;
    let fmt = text(a, "asset_format")?;
    if !item["assetFormats"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|f| f["assetFormatType"]["code"] == fmt)
    {
        return Err("Use a format code from this listing's details.".into());
    }
    let mut params = vec![("asset_format", fmt.to_owned())];
    if fmt == "unreal-engine" {
        params.push(("platform", text(a, "platform")?.into()));
        params.push(("engine_version", text(a, "engine_version")?.into()));
    } else if fmt == "metahuman" {
        if let Some(ver) = a["engine_version"].as_str() {
            params.push(("engine_version", ver.into()))
        }
    }
    let licenses = fab::licenses(item);
    let tiers = licenses.as_array().ok_or("Missing license information.")?;
    let free = tiers
        .iter()
        .filter(|t| t["isFree"] == true)
        .filter_map(|t| t["slug"].as_str())
        .collect::<Vec<_>>();
    if !free.is_empty()
        && free.len() < tiers.len()
        && !free.contains(&a["confirmed_license"].as_str().unwrap_or(""))
    {
        return Err("Show the free and paid licenses. Ask the user to confirm a free license slug before proceeding.".into());
    }
    if !signed_in {
        if free.is_empty() {
            return Err("A signed-in Epic account with this entitlement is required. Use Unreal Editor or Fab.".into());
        }
        if !project.accepted(Agreement::for_licenses(&licenses)) {
            return Ok(Resolved {
                view: review(project, item, false)?,
                files: HashMap::new(),
            });
        }
        params.push(("user_accepted_eula", "true".to_owned()));
    }
    let mut data = fetch(&params)?;
    let mut files = HashMap::new();
    let mut options = Vec::new();
    if let Some(Value::Array(rows)) = data.get_mut("downloadInfo").map(Value::take) {
        for row in rows {
            let key = file_key(&row);
            let direct = row["type"] == "binary" && text(&row, "downloadUrl").is_ok();
            options.push(json!({"file_id":key,"name":row["name"],"fileSize":row["fileSize"],"type":row["type"],
                "includedVariants":row["includedVariants"],"isMainFile":row["isMainFile"],
                "engineVersions":row["engineVersions"],"direct":direct}));
            if files.insert(key, row).is_some() {
                return Err(
                    "Fab returned indistinguishable variants. Use the native editor.".into(),
                );
            }
        }
    }
    Ok(Resolved {
        view: json!({"uid":id,"title":item["title"],"format":fmt,"files":options,"verse":data["verseInfo"],
        "url":item["fabUrl"],"licenses":licenses}),
        files,
    })
}

fn valid_part(part: &str) -> bool {
    if part.is_empty()
        || part.ends_with([' ', '.'])
        || part
            .chars()
            .any(|c| c.is_control() || r#"<>:"/|\?*"#.contains(c))
    {
        return false;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    !["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s))
    })
}
fn safe_relative(name: &str) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    let name = name.trim_end_matches(['/', '\\']);
    for (i, part) in name.split(['/', '\\']).enumerate() {
        if i >= 30 || !valid_part(part) {
            return Err("Unsafe archive path.".into());
        }
        path.push(part);
    }
    Ok(path)
}
fn unpack(archive: &Path, destination: &Path, budget: u64, extract: bool) -> Result<u64> {
    let file = File::open(archive).map_err(io_error)?;
    let mut zip = ZipArchive::new(BufReader::with_capacity(128 * 1024, file))
        .map_err(|_| "Fab did not return a valid ZIP.")?;
    if !extract {
        return Ok(0);
    }
    if zip.len() > MAX_ENTRIES {
        return Err("Too many ZIP entries.".into());
    }
    let available =
        fs2::available_space(archive.parent().ok_or("Invalid ZIP location.")?).map_err(io_error)?;
    let mut total = 0u64;
    let mut seen = HashSet::new();
    let mut paths = Vec::with_capacity(zip.len());
    for i in 0..zip.len() {
        let entry = zip
            .by_index_raw(i)
            .map_err(|_| "Invalid ZIP directory entry.")?;
        let rel = safe_relative(entry.name())?;
        if !seen.insert(rel.to_string_lossy().to_lowercase())
            || entry.is_symlink()
            || entry.encrypted()
        {
            return Err("Refusing ambiguous, linked or encrypted archive entries.".into());
        }
        total = total.checked_add(entry.size()).ok_or("Invalid ZIP size.")?;
        if total > budget || total > available {
            return Err(
                "Increase max_unpacked_mb or keep the archive packed. Check disk space.".into(),
            );
        }
        paths.push(rel);
    }
    for (i, rel) in paths.into_iter().enumerate() {
        let mut entry = zip.by_index(i).map_err(|_| "Unsupported ZIP entry.")?;
        let dest = destination.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&dest).map_err(io_error)?;
        } else {
            fs::create_dir_all(dest.parent().ok_or("Invalid archive path.")?).map_err(io_error)?;
            let mut output =
                BufWriter::with_capacity(128 * 1024, File::create_new(dest).map_err(io_error)?);
            let size = entry.size();
            let written = io::copy(
                &mut entry.by_ref().take(size.saturating_add(1)),
                &mut output,
            )
            .map_err(|_| "ZIP extraction failed.")?;
            if written != size {
                return Err("Unexpected ZIP entry size.".into());
            }
            output.flush().map_err(io_error)?;
        }
    }
    Ok(total)
}

struct HashWriter<W> {
    out: W,
    sha: Sha256,
    count: u64,
}
impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.out.write(buf)?;
        self.sha.update(&buf[..n]);
        self.count += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}
type Fingerprint = (u64, Option<SystemTime>, Option<SystemTime>);
type Digests = HashMap<PathBuf, (Fingerprint, String, Instant)>;
static HASHES: LazyLock<Mutex<Digests>> = LazyLock::new(Default::default);
fn fingerprint(m: &Metadata) -> Fingerprint {
    (m.len(), m.created().ok(), m.modified().ok())
}
fn digest(path: &Path) -> Result<String> {
    let stamp = fingerprint(&regular(path)?);
    if let Some((cached, hash, now)) = HASHES.lock().unwrap().get(path) {
        if stamp == *cached && stamp.2.is_some() && now.elapsed() < Duration::from_secs(120) {
            return Ok(hash.clone());
        }
    }
    let mut file = File::open(path).map_err(io_error)?;
    let mut sha = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(io_error)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    if fingerprint(&regular(path)?) != stamp {
        return Err("The archive changed during verification.".into());
    }
    let hash = format!("{:x}", sha.finalize());
    let mut cache = HASHES.lock().unwrap();
    if cache.len() >= 192 {
        cache.clear()
    }
    cache.insert(path.to_owned(), (stamp, hash.clone(), Instant::now()));
    Ok(hash)
}

fn valid_id(id: &str) -> bool {
    id.len() == 20
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn valid_file(name: &str) -> bool {
    valid_part(name)
        && !name.eq_ignore_ascii_case("asset.json")
        && !name.eq_ignore_ascii_case("files")
}
fn receipt(target: &Path, id: &str, key: &str) -> Result<Value> {
    let mut r = read_json(&target.join("asset.json"))?;
    if r["uid"] != id
        || r["file_id"] != key
        || r["seller"] != fab::NAME
        || !valid_file(text(&r, "file")?)
    {
        return Err("Local receipt does not match the selected Quixel file.".into());
    }
    text(&r, "title")?;
    // Never surface extra attributes injected into a local receipt.
    r.as_object_mut()
        .ok_or("Invalid receipt.")?
        .retain(|name, _| {
            matches!(
                name.as_str(),
                "uid"
                    | "title"
                    | "format"
                    | "url"
                    | "licenses"
                    | "file"
                    | "bytes"
                    | "sha256"
                    | "file_id"
                    | "saved_at"
                    | "seller"
                    | "unpacked_bytes"
            )
        });
    r["directory"] = json!(target);
    Ok(r)
}
fn describe(target: &Path, mut meta: Value, hit: bool) -> Result<Value> {
    let mut dirs = vec![(target.to_owned(), 0)];
    let mut paths = Vec::new();
    let mut entries = 0;
    while let Some((dir, depth)) = dirs.pop() {
        for ent in fs::read_dir(dir).map_err(io_error)? {
            let ent = ent.map_err(io_error)?;
            let path = ent.path();
            let attrs = ent.metadata().map_err(io_error)?;
            entries += 1;
            if entries > MAX_ENTRIES * 31 + 3 || depth > 31 {
                return Err("Too many files in local asset.".into());
            }
            if link_like(&attrs) {
                return Err("Unexpected link inside a local asset.".into());
            }
            if attrs.is_dir() {
                dirs.push((path, depth + 1))
            } else if attrs.is_file() && ent.file_name() != "asset.json" {
                paths.push(path)
            }
        }
    }
    meta["directory"] = json!(target);
    meta["file_count"] = json!(paths.len());
    if paths.len() > MAX_PATHS {
        paths.select_nth_unstable(MAX_PATHS);
        paths.truncate(MAX_PATHS);
    }
    paths.sort_unstable();
    meta["paths"] = json!(paths);
    meta["cache_hit"] = json!(hit);
    Ok(meta)
}

type Index = Arc<Vec<(String, Value)>>;
static INDEX: LazyLock<Cache<Index>> = LazyLock::new(|| Cache::new(6, 30, 32_768));
static REVISION: AtomicU64 = AtomicU64::new(0);
fn scan(folder: &Path) -> Result<Index> {
    let mut rows = Vec::new();
    if !check_folder(folder.parent().ok_or("Missing library folder.")?, false)?
        || !check_folder(folder, false)?
    {
        return Ok(Arc::new(rows));
    }
    for listing in fs::read_dir(folder).map_err(io_error)?.flatten() {
        let id = listing.file_name().to_string_lossy().into_owned();
        if Uuid::parse_str(&id).is_err() || !check_folder(&listing.path(), false).unwrap_or(false) {
            continue;
        }
        let Ok(variants) = fs::read_dir(listing.path()) else {
            continue;
        };
        for variant in variants.flatten() {
            let name = variant.file_name().to_string_lossy().into_owned();
            let Some(key) = name
                .strip_suffix("-open")
                .or_else(|| name.strip_suffix("-packed"))
            else {
                continue;
            };
            if !valid_id(key) || !check_folder(&variant.path(), false).unwrap_or(false) {
                continue;
            }
            if let Ok(meta) = receipt(&variant.path(), &id, key) {
                let words = format!(
                    "{} {} {}",
                    meta["title"].as_str().unwrap_or_default(),
                    id,
                    meta["file"].as_str().unwrap_or_default()
                )
                .to_lowercase();
                rows.push((words, meta));
            }
        }
    }
    Ok(Arc::new(rows))
}
fn local(folder: &Path, a: &Value) -> Result<Value> {
    // Concurrent scans share one snapshot. A completed transfer invalidates
    // even scans that started before its rename and are still in progress.
    let revision = REVISION.load(Ordering::Acquire);
    let rows = INDEX.get(
        format!("{revision}:{}", folder.display()),
        a["refresh"] == true,
        || scan(folder),
        |rows| rows.len(),
    )?;
    let limit = a["limit"].as_u64().unwrap_or(16) as usize;
    let query = a["query"].as_str().unwrap_or_default().to_lowercase();
    let words = query.split_whitespace().collect::<Vec<_>>();
    let hits = rows
        .iter()
        .filter(|(key, _)| words.iter().all(|w| key.contains(w)))
        .map(|(_, item)| item);
    let (matches, assets) = if words.is_empty() {
        (rows.len(), hits.take(limit).collect::<Vec<_>>())
    } else {
        let mut assets = Vec::new();
        let mut count = 0;
        for hit in hits {
            if count < limit {
                assets.push(hit)
            }
            count += 1;
        }
        (count, assets)
    };
    Ok(json!({"matches":matches,"assets":assets}))
}

impl Resolved {
    fn quality(&self, tier: &str) -> Result<String> {
        let suffix = format!("_{tier}");
        let mut matches = self.files.iter().filter(|(_, row)| {
            row["name"]
                .as_str()
                .and_then(|s| Path::new(s).file_stem())
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.to_ascii_lowercase().ends_with(&suffix))
        });
        if let (Some((id, _)), None) = (matches.next(), matches.next()) {
            return Ok(id.clone());
        }
        Err("No unique file for this quality. Select a specific ID from megascans_files.".into())
    }
}
struct Limits {
    bytes: u64,
    unpacked: u64,
    extract: bool,
}
impl Limits {
    fn from_args(a: &Value) -> Result<Self> {
        let mb = |field: &str, default: u64| {
            a[field]
                .as_u64()
                .unwrap_or(default)
                .checked_mul(MIB)
                .ok_or("Invalid size limit.")
        };
        Ok(Self {
            bytes: mb("max_mb", 1024)?,
            unpacked: mb("max_unpacked_mb", 4096)?,
            extract: a["extract"].as_bool().unwrap_or(true),
        })
    }
}
fn cached(
    target: &Path,
    project: &Project,
    id: &str,
    key: &str,
    format: &str,
    limits: &Limits,
) -> Result<Value> {
    let meta = receipt(target, id, key)?;
    if meta["format"] != format {
        return Err("Local receipt does not match the selected format.".into());
    }
    let size = meta["bytes"].as_u64().ok_or("Missing local file size.")?;
    if size > limits.bytes || meta["unpacked_bytes"].as_u64().unwrap_or_default() > limits.unpacked
    {
        return Err("Local file exceeds the supplied size limit.".into());
    }
    if !fab::signed_in() && !project.accepted(Agreement::for_licenses(&meta["licenses"])) {
        return review(project, fab::product(id, false)?.as_ref(), false);
    }
    let path = target.join(text(&meta, "file")?);
    if regular(&path)?.len() != size || digest(&path)? != text(&meta, "sha256")? {
        return Err("Cached archive changed. Leave it intact and inspect the local copy.".into());
    }
    describe(target, meta, true)
}

fn install(
    target: &Path,
    resolved: &Resolved,
    key: &str,
    limits: &Limits,
    transfer: impl FnOnce(&str, &mut dyn Write, u64) -> Result<u64>,
) -> Result<Value> {
    let row = resolved
        .files
        .get(key)
        .ok_or("Variant unavailable or changed. Refresh megascans_files and select again.")?;
    let url = text(row, "downloadUrl")
        .ok()
        .filter(|_| row["type"] == "binary")
        .ok_or("Use the Unreal Editor installer or the UEFN Verse path for this file type.")?;
    let name = text(row, "name")?;
    if !valid_file(name) {
        return Err("Invalid asset filename.".into());
    }
    let size = row["fileSize"]
        .as_u64()
        .filter(|&n| n > 0 && n <= limits.bytes)
        .ok_or("Unknown file size or download exceeds max_mb.")?;
    let parent = target.parent().ok_or("Missing download folder.")?;
    check_folder(parent, true)?;
    if fs2::available_space(parent).map_err(io_error)? < size {
        return Err("Not enough disk space.".into());
    }
    let tmp = Builder::new()
        .prefix(".partial-")
        .tempdir_in(parent)
        .map_err(io_error)?;
    let stage = tmp.path().join("asset");
    fs::create_dir(&stage).map_err(io_error)?;
    let path = stage.join(name);
    let out = BufWriter::with_capacity(256 * 1024, File::create_new(&path).map_err(io_error)?);
    let mut writer = HashWriter {
        out,
        sha: Sha256::new(),
        count: 0,
    };
    let count = transfer(url, &mut writer, size)?;
    writer.flush().map_err(io_error)?;
    if count != size || writer.count != size {
        return Err("Incomplete download. The partial file has been discarded.".into());
    }
    drop(writer.out);
    let hash = format!("{:x}", writer.sha.finalize());
    let view = &resolved.view;
    let mut meta = json!({"uid":view["uid"],"title":view["title"],"format":view["format"],
        "url":view["url"],"licenses":view["licenses"],"file":name,"bytes":count,"sha256":hash,
        "file_id":key,"saved_at":Utc::now().to_rfc3339(),"seller":fab::NAME});
    if path
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("zip"))
    {
        let bytes = unpack(&path, &stage.join("files"), limits.unpacked, limits.extract)?;
        if limits.extract {
            meta["unpacked_bytes"] = json!(bytes)
        }
    }
    save_json(&stage.join("asset.json"), &meta)?;
    let stamp = fingerprint(&regular(&path)?);
    fs::rename(stage, target).map_err(io_error)?;
    REVISION.fetch_add(1, Ordering::Release);
    let mut cache = HASHES.lock().unwrap();
    if cache.len() >= 192 {
        cache.clear()
    }
    cache.insert(target.join(name), (stamp, hash, Instant::now()));
    drop(cache);
    describe(target, meta, false)
}

// Requests for the same target serialize only with each other, even if one
// caller used a tier and another used its exact variant ID.
type WriterLocks = HashMap<PathBuf, Weak<Mutex<()>>>;
static WRITERS: LazyLock<Mutex<WriterLocks>> = LazyLock::new(Default::default);
fn writer_lock(path: &Path) -> Arc<Mutex<()>> {
    let mut active = WRITERS.lock().unwrap();
    active.retain(|_, item| item.strong_count() > 0);
    if let Some(lock) = active.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    active.insert(path.to_owned(), Arc::downgrade(&lock));
    lock
}
fn download(project: &Project, id: &str, a: &Value) -> Result<Value> {
    let limits = Limits::from_args(a)?;
    let format = text(a, "asset_format")?;
    let file_id = text(a, "file_id")?;
    let parent = project.assets.join(id);
    let suffix = if limits.extract { "open" } else { "packed" };
    let (key, resolved) = match file_id {
        "low" | "mid" | "high" | "raw" => {
            // A hint only selects a local candidate. Full receipt, agreement,
            // size and digest checks still run. Transfers always resolve again.
            let item = fab::product(id, false)?;
            if let Some(key) = local_id(&quality_scope(project, id, a), &item, file_id)
                .filter(|key| parent.join(format!("{key}-{suffix}")).is_dir())
            {
                (key, None)
            } else {
                let resolved = resolve(project, id, a)?;
                if resolved.view["status"].is_string() {
                    return Ok(resolved.view);
                }
                (resolved.quality(file_id)?, Some(resolved))
            }
        }
        key if valid_id(key) => (key.to_owned(), None),
        _ => return Err("Invalid file ID.".into()),
    };
    let target = parent.join(format!("{key}-{suffix}"));
    let lock = writer_lock(&target);
    let _guard = lock.lock().unwrap();
    let library = project.assets.parent().ok_or("Missing library folder.")?;
    if check_folder(library, false)?
        && check_folder(&project.assets, false)?
        && check_folder(&parent, false)?
        && check_folder(&target, false)?
    {
        return cached(&target, project, id, &key, format, &limits);
    }
    let resolved = match resolved {
        Some(r) => r,
        None => resolve(project, id, a)?,
    };
    if resolved.view["status"].is_string() {
        return Ok(resolved.view);
    }
    check_folder(library, true)?;
    check_folder(&project.assets, true)?;
    install(&target, &resolved, &key, &limits, fab::transfer)
}

// Only overlapping requests share a result. No completed download request
// lives in memory beyond its callers, and authorization stays per transfer.
static TRANSFERS: LazyLock<Cache<Value>> = LazyLock::new(|| Cache::new(0, 0, 0));

pub fn call(name: &str, args: &Value) -> Result<Value> {
    if name == "megascans_record_acceptance" {
        if fab::signed_in() {
            return Err("Signed-in acceptance is managed by Fab.".into());
        }
        return confirm(text(args, "review_id")?, text(args, "user_reply")?);
    }
    let project = Project::new(
        &expand_home(Path::new(text(args, "project")?)),
        &home().join(".megascans-mcp"),
        &vault(),
    )?;
    if name == "megascans_local" {
        return local(&project.assets, args);
    }
    let id = uid(args)?;
    match name {
        "megascans_license" => review(
            &project,
            fab::product(&id, false)?.as_ref(),
            fab::signed_in(),
        ),
        "megascans_files" => Ok(resolve(&project, &id, args)?.view),
        "megascans_download" => TRANSFERS.get(
            args.to_string(),
            false,
            || download(&project, &id, args),
            |_| 0,
        ),
        _ => Err("Unknown Megascans library tool.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tempfile::tempdir;
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn fixture(root: &Path) -> Project {
        Project::new(root, &root.join("settings"), &root.join("library")).unwrap()
    }
    fn archive(name: &str) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"texture").unwrap();
        writer.finish().unwrap().into_inner()
    }
    #[test]
    fn quality_ids_only_apply_to_current_listing_and_matching_options() {
        let tmp = tempdir().unwrap();
        let p = fixture(tmp.path());
        let a = json!({"asset_format":"gltf"});
        let scope = quality_scope(&p, "id", &a);
        let item = Arc::new(json!({"title":"test"}));
        let r = Resolved {
            view: Value::Null,
            files: HashMap::from([(
                "id123".to_string(),
                json!({"name":"example_low.zip","downloadUrl":"https://example.invalid/private"}),
            )]),
        };
        remember_ids(scope.clone(), &item, &r);
        assert_eq!(local_id(&scope, &item, "low").as_deref(), Some("id123"));
        assert_eq!(local_id(&scope, &item, "mid"), None);
        assert_eq!(local_id(&scope, &Arc::new((*item).clone()), "low"), None);
        for b in [
            json!({"asset_format":"fbx"}),
            json!({"asset_format":"gltf","confirmed_license":"personal"}),
        ] {
            assert!(local_id(&quality_scope(&p, "id", &b), &item, "low").is_none());
        }
    }
    #[test]
    fn compatible_file_ids() {
        let row = json!({"name":"file_é.zip","fileSize":7,"assetFormat":"gltf","includedVariants":{"e":true,"name":"🍎"}});
        assert_eq!(file_key(&row), "1bc90a9ad517652e496e");
        assert_eq!(
            file_key(
                &json!({"name":"rock_sandstone_rjeun_ue_low.zip","fileSize":1815747,
            "assetFormat":"asset-format/3d-exchange/gltf"})
            ),
            "53591c6698fc22c702ff"
        );
        #[cfg(windows)]
        assert_eq!(
            project_hash(Path::new(r"C:\work\quixel-megascans")),
            "9125af921d8fed6b9efc028315cc838fbc3e6fcb0021b09229ad3632a73c590a"
        );
    }
    #[test]
    fn agreements_are_project_and_license_specific() {
        let tmp = tempdir().unwrap();
        let p = fixture(tmp.path());
        let item = json!({"licenses":[{"isFree":true,"name":"Personal"}],"isFree":true});
        assert_eq!(
            review(&p, &item, true).unwrap()["status"],
            "account_managed"
        );
        assert_eq!(
            review(&p, &json!({"isFree":false}), false).unwrap()["status"],
            "sign_in_required"
        );
        let denied = review(&p, &item, false).unwrap();
        let id = text(&denied, "review_id").unwrap();
        assert!(confirm(id, "No").is_err());
        assert!(confirm(id, "Yes").is_err());
        let pending = review(&p, &item, false).unwrap();
        assert_eq!(pending["status"], "needs_user_acceptance");
        confirm(
            text(&pending, "review_id").unwrap(),
            text(&pending, "show_user_verbatim").unwrap(),
        )
        .unwrap();
        assert_eq!(review(&p, &item, false).unwrap()["status"], "accepted");
        assert!(!p.accepted(Agreement::EpicContent));
        let other = tempdir().unwrap();
        let other = Project::new(
            other.path(),
            &tmp.path().join("settings"),
            &tmp.path().join("library"),
        )
        .unwrap();
        assert!(!other.accepted(Agreement::Fab));
        assert!(Agreement::for_licenses(&json!([{"slug":"uem-legacy"}])) == Agreement::EpicContent);
        let uproject = tmp.path().join("game.uproject");
        File::create_new(&uproject).unwrap();
        assert_eq!(fixture(&uproject).id, p.id);
    }
    #[test]
    fn only_authorized_requests_reach_fab_and_only_the_file_description_is_public() {
        let tmp = tempdir().unwrap();
        let p = fixture(tmp.path());
        let mut item = json!({"uid":Uuid::new_v4().to_string(),
            "assetFormats":[{"assetFormatType":{"code":"gltf"}}],"isFree":false,
            "licenses":[{"name":"Personal","slug":"personal","isFree":false}]});
        let args = json!({"asset_format":"gltf"});
        assert!(resolve_item(&p, &item, &args, false, |_| panic!(
            "guest cannot access paid assets"
        ))
        .is_err());
        resolve_item(&p, &item, &args, true, |params| {
            assert!(!params.iter().any(|(k, _)| *k == "user_accepted_eula"));
            Ok(json!({}))
        })
        .unwrap();
        item["isFree"] = json!(true);
        item["licenses"][0]["isFree"] = json!(true);
        let review = resolve_item(&p, &item, &args, false, |_| {
            panic!("review must come first")
        })
        .unwrap();
        assert_eq!(review.view["status"], "needs_user_acceptance");
        confirm(text(&review.view, "review_id").unwrap(), "Yes").unwrap();
        let files=resolve_item(&p,&item,&args,false,|params|{
            assert!(params.contains(&("user_accepted_eula","true".into())));
            Ok(json!({"downloadInfo":[{"type":"binary","name":"a_low.zip","downloadUrl":"https://example.invalid/private"}]}))
        }).unwrap();
        assert_eq!(files.view["files"][0]["direct"], true);
        assert!(!files.view.to_string().contains("private"));
        item["licenses"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"Professional","slug":"professional","isFree":false}));
        assert!(resolve_item(&p, &item, &args, false, |_| panic!(
            "must confirm mixed license"
        ))
        .is_err());
        resolve_item(
            &p,
            &item,
            &json!({"asset_format":"gltf","confirmed_license":"personal"}),
            false,
            |_| Ok(json!({})),
        )
        .unwrap();
    }
    #[test]
    fn rejects_unsafe_zip_entries_before_extracting() {
        for name in [
            "../outside",
            "/absolute",
            "C:/drive",
            r"docs\..\out",
            "foo:bar",
            "con.txt",
            "LPT1",
            "Nul",
            "PRN",
            "trailing. ",
        ] {
            assert!(safe_relative(name).is_err(), "{name}");
        }
        let tmp = tempdir().unwrap();
        let zip = tmp.path().join("source.zip");
        let folder = tmp.path().join("files");
        fs::write(&zip, archive("../outside")).unwrap();
        assert!(unpack(&zip, &folder, MIB, true).is_err());
        assert!(!tmp.path().join("outside").exists());
        fs::write(&zip, archive("folder/texture.png")).unwrap();
        assert!(unpack(&zip, &folder, 6, true).is_err());
        assert!(!folder.exists());
        assert_eq!(unpack(&zip, &folder, 7, true).unwrap(), 7);
        assert_eq!(
            fs::read(folder.join("folder/texture.png")).unwrap(),
            b"texture"
        );
    }
    #[test]
    fn quality_selects_only_unique_tiers() {
        let mut resolved = Resolved {
            view: json!({}),
            files: HashMap::new(),
        };
        for tier in ["low", "mid", "high", "raw"] {
            resolved
                .files
                .insert(tier.into(), json!({"name":format!("asset_{tier}.zip")}));
            assert_eq!(resolved.quality(tier).unwrap(), tier);
        }
        resolved
            .files
            .insert("conflict".into(), json!({"name":"different_LOW.zip"}));
        assert!(resolved.quality("low").is_err());
    }
    #[test]
    fn staged_download_is_verified_searchable_and_does_not_store_links() {
        let tmp = tempdir().unwrap();
        let project = fixture(tmp.path());
        let id = Uuid::new_v4().to_string();
        save_json(
            &project.receipt(Agreement::Fab),
            &json!({"project":project.id,"statement":Agreement::Fab.statement()}),
        )
        .unwrap();
        let bytes = archive("texture.png");
        let row = json!({"name":"rock_low.zip","type":"binary","downloadUrl":"https://example.invalid/private-url","fileSize":bytes.len()});
        let key = file_key(&row);
        let resolved = Resolved {
            view: json!({"uid":id,"title":"Sandstone","format":"gltf","licenses":[{"name":"Personal","isFree":true}]}),
            files: HashMap::from([(key.clone(), row)]),
        };
        let target = project.assets.join(&id).join(format!("{key}-open"));
        let limits = Limits::from_args(&json!({})).unwrap();
        assert!(install(&target, &resolved, &key, &limits, |_, _, _| Ok(0)).is_err());
        assert!(!target.exists());
        assert_eq!(local(&project.assets, &json!({})).unwrap()["matches"], 0);
        let result = install(&target, &resolved, &key, &limits, |_, sink, size| {
            assert_eq!(size, bytes.len() as u64);
            sink.write_all(&bytes).unwrap();
            Ok(size)
        })
        .unwrap();
        assert_eq!(result["file_count"], 2);
        assert_eq!(result["sha256"], format!("{:x}", Sha256::digest(&bytes)));
        assert!(!result.to_string().contains("private-url"));
        assert!(!fs::read_to_string(target.join("asset.json"))
            .unwrap()
            .contains("private-url"));
        let hits = local(&project.assets, &json!({"query":"SAND rock"})).unwrap();
        assert_eq!(hits["matches"], 1);
        let args = json!({"file_id":key,"asset_format":"gltf"});
        assert_eq!(download(&project, &id, &args).unwrap()["cache_hit"], true);
        fs::write(target.join("rock_low.zip"), b"changed").unwrap();
        assert!(download(&project, &id, &args).is_err());
    }
}
