//! Bridge to the Fab toolset in a running local Unreal Editor. Account and
//! entitlement handling stay inside the editor. Never relay raw editor errors.
use regex::Regex;
use reqwest::{blocking::Client, header::CONTENT_TYPE, redirect::Policy, Method};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const SELLER: &str = "o-cbf5bbfdb340d6a839b5520cb31328";
const FAB: &str = "FabToolset.FabToolset";
const PROTOCOL: &str = "2025-11-25";
const MISSING: &str =
    "The editor does not expose the Fab toolset. Enable Fab and Toolset Registry.";
const BAD_REPLY: &str = "Unexpected Unreal Fab response. Check the editor before retrying.";
const INVALID_OPTION: &str =
    "Use a current Quixel option from megascans_library for this editor and listing.";
type Reply = Result<Value, String>;

fn items(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(v: &Value) -> String {
    let s = v.as_str().unwrap_or_default();
    let lower = s.to_ascii_lowercase();
    if lower.contains("://") || lower.contains("bearer") || lower.contains("signature=") {
        return "[omitted]".into();
    }
    s.chars().take(240).collect()
}

fn unpack(result: Value) -> Reply {
    let content = items(&result["content"])
        .iter()
        .find(|v| v["type"] == "text")
        .and_then(|v| v["text"].as_str())
        .unwrap_or("");
    if result["isError"] == true {
        let reason = content.to_ascii_lowercase();
        let contains = |patterns: &[&str]| patterns.iter().any(|p| reason.contains(p));
        return Err(if contains(&["eula", "license agreement"]) {
            "Review and accept the applicable agreement in the editor's Fab tab."
        } else if contains(&["sign in", "signed in", "sign-in"]) {
            "Sign in to Fab in Unreal Editor, then check megascans_library."
        } else if contains(&["license", "own"]) {
            "Fab could not verify the account's entitlement. Check the listing on Fab."
        } else {
            "Unreal rejected the Fab call. Inspect the editor before retrying."
        }
        .into());
    }
    let mut value = if result["structuredContent"].is_null() {
        Value::String(content.into())
    } else {
        result["structuredContent"].clone()
    };
    for _ in 0..5 {
        if let Some(s) = value.as_str() {
            value = serde_json::from_str(s).map_err(|_| BAD_REPLY)?;
        } else if let Some(inner) = value.get_mut("returnValue") {
            value = inner.take();
        } else if value.is_object() {
            return Ok(value);
        } else {
            break;
        }
    }
    Err(BAD_REPLY.into())
}

// SSE may contain progress events and notifications before the requested result.
// Return on a matching id, even if the server keeps the stream open.
fn read_rpc(body: impl Read, streamed: bool, id: &str) -> Reply {
    let mut input = BufReader::new(body.take(16 * 1024 * 1024));
    let mut response: Value = if streamed {
        let mut data = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            let eof = input.read_line(&mut line).map_err(|_| BAD_REPLY)? == 0;
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(part) = line.strip_prefix("data:") {
                data.push_str(part);
                data.push('\n');
            } else if line.is_empty() && !data.is_empty() {
                let event: Value = serde_json::from_str(&data).map_err(|_| BAD_REPLY)?;
                if event["id"] == id {
                    break event;
                }
                data.clear();
            }
            if eof {
                return Err(BAD_REPLY.into());
            }
        }
    } else {
        serde_json::from_reader(input).map_err(|_| BAD_REPLY)?
    };
    if response["jsonrpc"] != "2.0"
        || response["id"] != id
        || response.get("error").is_some()
        || !response["result"].is_object()
    {
        return Err(BAD_REPLY.into());
    }
    Ok(response["result"].take())
}

struct Session {
    client: Client,
    url: String,
    session_id: String,
    protocol: String,
    indirect: bool,
    deadline: Instant,
    offline: String,
}

impl Session {
    fn connect(port: u16) -> Result<Self, String> {
        let offline = format!("Unreal MCP did not complete the request on local port {port}. Check the open editor and its MCP settings. Inspect pending downloads before retrying.");
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .build()
            .map_err(|_| offline.clone())?;
        let mut s = Self {
            client,
            url: format!("http://127.0.0.1:{port}/mcp"),
            session_id: String::new(),
            protocol: PROTOCOL.into(),
            indirect: false,
            deadline: Instant::now() + Duration::from_secs(46),
            offline,
        };
        let init = s.rpc(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL, "capabilities": {},
                "clientInfo": {"name": "quixel-megascans", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        match init["protocolVersion"].as_str() {
            Some(version @ (PROTOCOL | "2025-06-18")) => s.protocol = version.to_owned(),
            _ => return Err(BAD_REPLY.into()),
        }
        s.rpc("notifications/initialized", json!({}))?;
        s.discover()?;
        Ok(s)
    }

    fn request(&self, method: Method) -> reqwest::blocking::RequestBuilder {
        let req = self
            .client
            .request(method, &self.url)
            .header("accept", "application/json, text/event-stream");
        if self.session_id.is_empty() {
            return req;
        }
        req.header("Mcp-Session-Id", &self.session_id)
            .header("Mcp-Protocol-Version", &self.protocol)
    }

    fn rpc(&mut self, method: &str, params: Value) -> Reply {
        let timeout = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| self.offline.clone())?
            .min(Duration::from_secs(42));
        let notify = method == "notifications/initialized";
        let id = Uuid::new_v4().to_string();
        let mut msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if !notify {
            msg["id"] = json!(id);
        }
        let response = self
            .request(Method::POST)
            .timeout(timeout)
            .json(&msg)
            .send()
            .map_err(|_| self.offline.clone())?;
        if !response.status().is_success() {
            return Err(self.offline.clone());
        }
        if notify {
            return Ok(Value::Null);
        }
        if method == "initialize" {
            self.session_id = response
                .headers()
                .get("Mcp-Session-Id")
                .and_then(|h| h.to_str().ok())
                .filter(|id| matches!(id.len(), 32 | 36) && Uuid::try_parse(id).is_ok())
                .ok_or(BAD_REPLY)?
                .to_owned();
        }
        let streamed = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().starts_with("text/event-stream"));
        read_rpc(response, streamed, &id)
    }

    fn discover(&mut self) -> Result<(), String> {
        let mut params = json!({});
        let mut tools = HashSet::new();
        for _ in 0..100 {
            let page = self.rpc("tools/list", params)?;
            tools.extend(
                items(&page["tools"])
                    .iter()
                    .filter_map(|v| v["name"].as_str().map(str::to_owned)),
            );
            if tools.contains("call_tool") {
                self.indirect = true;
                if tools.contains("describe_toolset") {
                    let result = self.tool("describe_toolset", json!({"toolset_name": FAB}))?;
                    if result["isError"] == true || unpack(result)?["name"] != FAB {
                        return Err(MISSING.into());
                    }
                } else if tools.contains("list_toolsets") {
                    let result = self.tool("list_toolsets", json!({}))?;
                    if result["isError"] == true
                        || !items(&result["content"])
                            .iter()
                            .any(|v| v["text"].as_str().is_some_and(|s| s.contains(FAB)))
                    {
                        return Err(MISSING.into());
                    }
                }
                return Ok(());
            }
            if tools.contains(&format!("{FAB}.SearchFabMyLibrary")) {
                return Ok(());
            }
            let Some(cursor) = page["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
                break;
            };
            params = json!({"cursor": cursor});
        }
        Err(MISSING.into())
    }

    fn tool(&mut self, name: &str, args: Value) -> Reply {
        self.rpc("tools/call", json!({"name": name, "arguments": args}))
    }

    fn fab(&mut self, name: &str, args: Value) -> Reply {
        let result = if self.indirect {
            self.tool(
                "call_tool",
                json!({"toolset_name": FAB, "tool_name": name, "arguments": args}),
            )?
        } else {
            self.tool(&format!("{FAB}.{name}"), args)?
        };
        unpack(result)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.session_id.is_empty() {
            let _ = self
                .request(Method::DELETE)
                .timeout(Duration::from_secs(2))
                .send();
        }
    }
}

// UE 5.8 does not include a project path in initialize. Keep the actual log
// handles from before the handshake so a file rotation cannot supply old data.
struct Project {
    path: String,
    logs: Vec<(File, u64)>,
}

fn local(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        path.is_absolute()
            && matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    }
    #[cfg(not(windows))]
    {
        path.is_absolute()
    }
}

impl Project {
    fn snapshot(name: &str) -> Result<Self, String> {
        const INVALID: &str = "Specify the absolute path to the open local .uproject.";
        let valid = |p: &Path| {
            local(p)
                && p.extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("uproject"))
        };
        let path = Path::new(name);
        if !valid(path) {
            return Err(INVALID.into());
        }
        let path = path.canonicalize().map_err(|_| INVALID)?;
        if !valid(&path) || !path.is_file() {
            return Err(INVALID.into());
        }
        let root = path.parent().ok_or(INVALID)?;
        let stem = path.file_stem().and_then(|s| s.to_str()).ok_or(INVALID)?;
        let matches = Regex::new(&format!(
            r"(?i)^{}(?:_[0-9][^/]*)?\.log$",
            regex::escape(stem)
        ))
        .map_err(|_| INVALID)?;
        let mut logs = vec![];
        if let Ok(folder) = root.join("Saved/Logs").canonicalize() {
            if folder.starts_with(root) {
                for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                    if !matches.is_match(&entry.file_name().to_string_lossy())
                        || !entry.file_type().is_ok_and(|t| t.is_file())
                    {
                        continue;
                    }
                    if let Ok(file) = File::open(entry.path()) {
                        if let Ok(stat) = file.metadata() {
                            logs.push((file, stat.len()));
                        }
                    }
                }
            }
        }
        let path = path.to_str().ok_or(INVALID)?;
        #[cfg(windows)]
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);
        Ok(Self {
            path: path.to_owned(),
            logs,
        })
    }

    fn marker(&mut self, id: &str) -> bool {
        if Uuid::try_parse(id).is_err() {
            return false;
        }
        let marker = format!("Session initialized: {id}");
        let wide: Vec<u8> = marker.encode_utf16().flat_map(u16::to_le_bytes).collect();
        self.logs.iter_mut().any(|(log, offset)| {
            let Ok(stat) = log.metadata() else {
                return false;
            };
            let start = (*offset).max(stat.len().saturating_sub(262144));
            if start >= stat.len() || log.seek(SeekFrom::Start(start)).is_err() {
                return false;
            }
            let mut tail = Vec::new();
            log.take(262144).read_to_end(&mut tail).is_ok()
                && (tail.windows(marker.len()).any(|s| s == marker.as_bytes())
                    || tail.windows(wide.len()).any(|s| s == wide))
        })
    }

    fn verify(mut self, id: &str) -> Result<String, String> {
        for _ in 0..10 {
            if self.marker(id) {
                return Ok(self.path);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Err("Could not confirm this editor is running the named project. Check its MCP port and standard Saved/Logs output.".into())
    }
}

#[derive(Clone, PartialEq)]
struct Choice {
    expires: Instant,
    port: u16,
    args: Value,
    project: Option<String>,
    variants: HashSet<String>,
}

type Store = HashMap<String, Choice>;
static OPTIONS: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn options() -> Result<std::sync::MutexGuard<'static, Store>, String> {
    OPTIONS.lock().map_err(|_| INVALID_OPTION.into())
}

fn choice(store: &mut Store, port: u16, uid: &str, title: &str, option: &Value) -> Option<Value> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^UE_[0-9]+\.[0-9]+$").unwrap());
    let fmt = option["assetFormat"].as_str()?;
    let mut args = json!({"listingId": uid, "title": title, "assetFormat": fmt});
    match fmt {
        "unreal-engine"
            if option["distributionMethod"] == "asset_pack"
                && VERSION.is_match(option["engineVersion"].as_str()?) =>
        {
            args["distributionMethod"] = json!("asset_pack");
            args["engineVersion"] = option["engineVersion"].clone();
        }
        "gltf" | "glb" | "fbx" | "converted-files" => (),
        _ => return None,
    }
    if store.len() >= 1000 {
        if let Some(key) = store
            .iter()
            .min_by_key(|(_, opt)| opt.expires)
            .map(|(key, _)| key.clone())
        {
            store.remove(&key);
        }
    }
    let key = Uuid::new_v4().to_string();
    let out = json!({"option_id": key, "format": fmt, "engine_version": args["engineVersion"]});
    store.insert(
        key,
        Choice {
            expires: Instant::now() + Duration::from_secs(900),
            port,
            args,
            project: None,
            variants: HashSet::new(),
        },
    );
    Some(out)
}

fn listing_id(v: &Value) -> Option<String> {
    Uuid::try_parse(v.as_str()?).ok().map(|u| u.to_string())
}

fn results(page: Value, owned: bool, port: u16) -> Reply {
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^https://(?:www\.)?fab\.com/(?:[a-zA-Z-]+/)?listings/([0-9a-f-]+)/?$").unwrap()
    });
    let mut store = options()?;
    store.retain(|_, opt| opt.expires > Instant::now());
    let mut rows = Vec::new();
    for item in items(&page["results"]) {
        if item["sellerId"] != SELLER || item["mature"] == true {
            continue;
        }
        let Some(uid) = listing_id(&item["listingId"]) else {
            continue;
        };
        let title = text(&item["title"]);
        let allowed = item[if owned { "owned" } else { "free" }] == true;
        let mut choices = Vec::new();
        if allowed && !title.is_empty() && item["title"] == title {
            choices.extend(
                items(&item["installOptions"])
                    .iter()
                    .filter_map(|o| choice(&mut store, port, &uid, &title, o)),
            );
        }
        let url = item["fabUrl"]
            .as_str()
            .filter(|s| LINK.captures(s).is_some_and(|c| c[1] == uid));
        let labels = |key: &str| {
            items(&item[key])
                .iter()
                .filter(|s| s.is_string())
                .map(text)
                .collect::<Vec<_>>()
        };
        let reason = text(&item["notInstallableReason"]);
        rows.push(json!({
            "listing_id": uid, "title": title, "fab_url": url,
            "owned": owned.then_some(allowed), "free": (!owned).then_some(item["free"].as_bool()).flatten(),
            "formats": labels("assetFormats"), "licenses": labels("licenses"),
            "unavailable_reason": (!reason.is_empty()).then_some(reason), "options": choices
        }));
    }
    let cursor = page["nextCursor"].as_str().filter(|s| {
        s.len() <= 4096 && !s.contains("://") && !s.to_ascii_lowercase().contains("bearer")
    });
    Ok(
        json!({"source": if owned { "owned" } else { "catalog" }, "results": rows, "next_cursor": cursor}),
    )
}

fn library(session: &mut Session, args: &Value, port: u16) -> Reply {
    let owned = args["source"] == "owned";
    let query = args["query"].as_str().unwrap_or_default();
    let mut params = json!({
        "sellers": SELLER, "keywords": query, "count": args["count"], "cursor": args["cursor"]
    });
    let method = if owned {
        params["sortBy"] = json!(if query.trim().is_empty() {
            "newest"
        } else {
            "relevance"
        });
        "SearchFabMyLibrary"
    } else {
        "SearchFabListings"
    };
    results(session.fab(method, params)?, owned, port)
}

fn selected(args: &Value, port: u16) -> Result<(String, Choice), String> {
    if args["authorized"] != true {
        return Err(
            "Installation requires the user's authorization for this listing and project.".into(),
        );
    }
    let id = listing_id(&args["listing_id"]).ok_or(INVALID_OPTION)?;
    let key = listing_id(&args["option_id"]).ok_or(INVALID_OPTION)?;
    let saved = options()?
        .get(&key)
        .filter(|s| s.port == port && s.args["listingId"] == id && s.expires > Instant::now())
        .cloned()
        .ok_or(INVALID_OPTION)?;
    if (!saved.variants.is_empty() || !args["file_id"].is_null())
        && !args["file_id"]
            .as_str()
            .is_some_and(|id| saved.variants.contains(id))
    {
        return Err("Use a file_id from this option's choose-file reply.".into());
    }
    Ok((key, saved))
}

fn submit(
    key: String,
    mut saved: Choice,
    project: String,
    file_id: Option<&str>,
    mut fab: impl FnMut(&str, Value) -> Reply,
) -> Reply {
    static FILE_ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,256}$").unwrap());
    if saved.project.as_ref().is_some_and(|p| p != &project) {
        return Err("This choice belongs to another project.".into());
    }
    let uid = &saved.args["listingId"];
    let info = fab("GetFabListingDetails", json!({"listingId": uid}))?;
    if info["listingId"] != *uid
        || info["seller"] != "Quixel Megascans"
        || info.get("sellerId").is_some_and(|s| s != SELLER)
        || info["title"] != saved.args["title"]
        || !items(&info["assetFormats"]).contains(&saved.args["assetFormat"])
    {
        return Err(
            "The listing no longer matches its Quixel search result. Refresh megascans_library."
                .into(),
        );
    }
    let mut params = saved.args.clone();
    if let Some(id) = file_id {
        params["fileId"] = json!(id);
    }
    // Consume before the side effect. A lost reply must never trigger a retry.
    {
        let mut store = options()?;
        if store.get(&key) != Some(&saved) || saved.expires <= Instant::now() {
            return Err(INVALID_OPTION.into());
        }
        store.remove(&key);
    }
    let response = fab("InstallFabListing", params)?;
    let status = response["status"].as_str().unwrap_or_default();
    if response["listingId"] != *uid
        || !matches!(
            status,
            "choose-file" | "handed-to-editor" | "already-in-progress"
        )
    {
        return Err("Unconfirmed handoff. Check the editor before retrying.".into());
    }
    let mut out = json!({"project": project, "listing_id": uid, "status": status, "completion_verified": false});
    if status == "choose-file" {
        saved.project = Some(project);
        saved.variants.clear();
        let mut files = Vec::new();
        for f in items(&response["files"]) {
            if let Some(id) = f["fileId"].as_str().filter(|id| FILE_ID.is_match(id)) {
                saved.variants.insert(id.into());
                files.push(json!({"file_id": id, "name": text(&f["fileName"])}));
            }
        }
        if files.is_empty() {
            return Err(BAD_REPLY.into());
        }
        out["files"] = Value::Array(files);
        out["option_id"] = json!(key);
        options()?.insert(key, saved);
    }
    Ok(out)
}

pub fn call(name: &str, args: &Value) -> Result<Value, String> {
    let port = args["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p >= 1024)
        .ok_or("Invalid editor MCP port.")?;
    let project = args["project_file"].as_str().unwrap_or_default();
    match name {
        "megascans_editor_status" => {
            let snapshot = (!project.is_empty())
                .then(|| Project::snapshot(project))
                .transpose()?;
            let status = Session::connect(port)
                .and_then(|editor| snapshot.map(|p| p.verify(&editor.session_id)).transpose());
            Ok(match status {
                Ok(path) => {
                    json!({"available": true, "port": port, "toolset": FAB, "verified_project": path})
                }
                Err(reason) => json!({"available": false, "port": port, "reason": reason}),
            })
        }
        "megascans_library" => library(&mut Session::connect(port)?, args, port),
        "megascans_install" => {
            let (key, saved) = selected(args, port)?;
            let snapshot = Project::snapshot(project)?;
            let mut editor = Session::connect(port)?;
            let path = snapshot.verify(&editor.session_id)?;
            submit(
                key,
                saved,
                path,
                args["file_id"].as_str(),
                |tool, params| editor.fab(tool, params),
            )
        }
        "megascans_sign_in" => {
            let response = Session::connect(port)?.fab("FabSignIn", json!({}))?;
            if response["status"] != "browser-opened" {
                return Err(
                    "Could not confirm sign-in started. Check the editor's Fab tab.".into(),
                );
            }
            Ok(
                json!({"status": "browser-opened", "next": "Complete browser sign-in, then retry megascans_library."}),
            )
        }
        _ => Err("Unknown Unreal editor tool.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpListener, thread};

    fn item() -> Value {
        json!({
            "listingId": Uuid::new_v4().to_string(), "sellerId": SELLER, "seller": "Quixel Megascans",
            "owned": true, "free": false, "title": "Beach Cliff", "assetFormats": ["gltf"],
            "installOptions": [{"assetFormat": "gltf"}],
            "fabUrl": "https://www.fab.com/listings/123?signature=secret",
            "thumbnail": "https://example.invalid/?signature=secret"
        })
    }

    #[test]
    fn project_checks_only_current_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("Probe.uproject");
        let logs = dir.path().join("Saved/Logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(&project, "{}").unwrap();
        let log = logs.join("Probe_2.log");
        let id = Uuid::new_v4().simple().to_string();
        let marker = format!("Session initialized: {id}");
        fs::write(&log, &marker).unwrap();
        let mut snapshot = Project::snapshot(project.to_str().unwrap()).unwrap();
        assert!(!snapshot.marker(&id));
        let mut file = fs::OpenOptions::new().append(true).open(log).unwrap();
        file.write_all(
            &marker
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(!snapshot.marker(&Uuid::new_v4().to_string()));
        assert!(snapshot.marker(&id));
        assert!(Project::snapshot("relative.uproject").is_err());
    }

    #[test]
    fn filters_results_and_options() {
        let mut other = item();
        other["sellerId"] = json!("other");
        let mut excluded = item();
        excluded["mature"] = json!(true);
        let page = json!({"results":[other, excluded, item()], "nextCursor":"https://example.invalid/secret"});
        let data = results(page, false, 8000).unwrap();
        assert!(!data.to_string().contains("secret"));
        assert_eq!(items(&data["results"]).len(), 1);
        assert_eq!(data["results"][0]["options"], json!([]));
        let mut pack = item();
        pack["free"] = json!(true);
        pack["installOptions"] = json!([
            {"assetFormat": "unreal-engine", "engineVersion": "UE_5.8", "distributionMethod": "asset_pack"},
            {"assetFormat": "unreal-engine", "engineVersion": "UE_5.8", "distributionMethod": "project"},
            {"assetFormat": "unknown"}
        ]);
        let allowed = results(json!({"results":[pack]}), false, 8000).unwrap();
        assert_eq!(items(&allowed["results"][0]["options"]).len(), 1);
        assert_eq!(
            allowed["results"][0]["options"][0]["engine_version"],
            "UE_5.8"
        );
    }

    #[test]
    fn installation_checks_and_variants() {
        let info = item();
        let page = results(json!({"results":[info]}), true, 8000).unwrap();
        let mut args = json!({"option_id": page["results"][0]["options"][0]["option_id"],
            "listing_id": info["listingId"], "authorized": false});
        assert!(selected(&args, 8000).is_err());
        args["authorized"] = json!(true);
        assert!(selected(&args, 8001).is_err());
        let mut wrong = args.clone();
        wrong["listing_id"] = json!(Uuid::new_v4().to_string());
        assert!(selected(&wrong, 8000).is_err());

        let (key, saved) = selected(&args, 8000).unwrap();
        let mut other = info.clone();
        other["sellerId"] = json!("other");
        assert!(
            submit(key.clone(), saved.clone(), "A".into(), None, |tool, _| {
                assert_eq!(tool, "GetFabListingDetails");
                Ok(other.clone())
            })
            .is_err()
        );
        let out = submit(key, saved, "A".into(), None, |tool, _| match tool {
            "GetFabListingDetails" => Ok(info.clone()),
            "InstallFabListing" => Ok(
                json!({"listingId": info["listingId"], "status": "choose-file",
                "files": [{"fileId":"abc", "fileName":"Low.zip"}, {"fileId":"../bad"}]}),
            ),
            _ => unreachable!(),
        })
        .unwrap();
        assert_eq!(out["files"], json!([{"file_id":"abc", "name":"Low.zip"}]));
        assert!(selected(&args, 8000).is_err());
        args["file_id"] = json!("bad");
        assert!(selected(&args, 8000).is_err());
        args["file_id"] = json!("abc");
        let (key, saved) = selected(&args, 8000).unwrap();
        assert!(submit(
            key.clone(),
            saved.clone(),
            "B".into(),
            Some("abc"),
            |_, _| unreachable!()
        )
        .is_err());
        let out = submit(
            key,
            saved,
            "A".into(),
            Some("abc"),
            |tool, params| match tool {
                "GetFabListingDetails" => Ok(info.clone()),
                "InstallFabListing" => {
                    assert_eq!(params["fileId"], "abc");
                    Ok(json!({"listingId": info["listingId"], "status": "handed-to-editor"}))
                }
                _ => unreachable!(),
            },
        )
        .unwrap();
        assert_eq!(out["completion_verified"], false);
        assert!(selected(&args, 8000).is_err());
    }

    #[test]
    fn errors_never_leak_editor_content() {
        let result = json!({"isError": true, "content": [
            {"type":"text","text":"Sign in with Bearer secret https://www.fab.com/?token=secret"}
        ]});
        let msg = unpack(result).unwrap_err();
        assert!(msg.contains("Sign in"));
        assert!(!msg.contains("secret"));
        assert!(read_rpc(
            &b"{\"id\":\"another\",\"jsonrpc\":\"2.0\",\"result\":{}}"[..],
            false,
            "id"
        )
        .is_err());
    }

    fn output(v: Value) -> Value {
        let text = json!({"returnValue":v.to_string()}).to_string();
        json!({"content":[{"type":"text","text":text}]})
    }

    // Exercise the real HTTP transport against a local stub, without an editor.
    #[test]
    fn editor_wire_modes() {
        for indirect in [false, true] {
            let mock = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = mock.local_addr().unwrap().port();
            let worker = thread::spawn(move || {
                let session = Uuid::new_v4().simple().to_string();
                let mut methods = Vec::new();
                loop {
                    let (mut socket, _) = mock.accept().unwrap();
                    let mut reader = BufReader::new(&socket);
                    let mut headers = String::new();
                    while !headers.ends_with("\r\n\r\n") {
                        assert!(reader.read_line(&mut headers).unwrap() > 0);
                    }
                    let headers = headers.to_ascii_lowercase();
                    if !methods.is_empty() {
                        assert!(headers.contains(&format!("mcp-session-id: {session}")));
                        assert!(headers.contains(&format!("mcp-protocol-version: {PROTOCOL}")));
                    }
                    if headers.starts_with("delete /mcp ") {
                        write!(socket,"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                        break;
                    }
                    let n = headers
                        .lines()
                        .find_map(|s| s.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut bytes = vec![0; n];
                    reader.read_exact(&mut bytes).unwrap();
                    let req: Value = serde_json::from_slice(&bytes).unwrap();
                    let method = req["method"].as_str().unwrap();
                    methods.push(method.to_owned());
                    let params = &req["params"];
                    let result = match method {
                        "initialize" => json!({"protocolVersion": PROTOCOL}),
                        "notifications/initialized" => {
                            assert!(req.get("id").is_none());
                            write!(socket,"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                            continue;
                        }
                        "tools/list" if indirect => {
                            json!({"tools":[{"name":"call_tool"},{"name":"describe_toolset"}]})
                        }
                        "tools/list" => {
                            json!({"tools":[{"name":format!("{FAB}.SearchFabMyLibrary")}]})
                        }
                        "tools/call" if params["name"] == "describe_toolset" => {
                            output(json!({"name": FAB}))
                        }
                        "tools/call" => {
                            let args = if indirect {
                                assert_eq!(params["name"], "call_tool");
                                assert_eq!(params["arguments"]["toolset_name"], FAB);
                                assert_eq!(params["arguments"]["tool_name"], "SearchFabMyLibrary");
                                &params["arguments"]["arguments"]
                            } else {
                                assert_eq!(params["name"], format!("{FAB}.SearchFabMyLibrary"));
                                &params["arguments"]
                            };
                            assert_eq!(args["sellers"], SELLER);
                            assert_eq!(args["sortBy"], "newest");
                            output(json!({"results":[item()]}))
                        }
                        _ => unreachable!(),
                    };
                    let body = json!({"jsonrpc":"2.0","id":req["id"],"result":result}).to_string();
                    let (mime, body) = if indirect {
                        ("text/event-stream", format!(": ping\r\ndata: {{\"method\":\"notifications/progress\"}}\r\n\r\nevent: message\r\ndata: {body}\r\n\r\n"))
                    } else {
                        ("application/json", body)
                    };
                    write!(socket,"HTTP/1.1 200 OK\r\nMcp-Session-Id: {session}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
                }
                assert_eq!(
                    &methods[..3],
                    ["initialize", "notifications/initialized", "tools/list"]
                );
            });
            let result = call(
                "megascans_library",
                &json!({
                    "port":port,"source":"owned","query":"","count":10,"cursor":""
                }),
            )
            .unwrap();
            assert_eq!(result["results"][0]["title"], "Beach Cliff");
            worker.join().unwrap();
        }
    }
}
