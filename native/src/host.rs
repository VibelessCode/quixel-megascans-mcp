//! Native, bounded MCP stdio transport. Tool descriptors are compiled into the
//! binary. Validate the subset of JSON Schema used by these descriptors before
//! dispatch, including nested defaults and closed object fields.
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Write},
    sync::{mpsc, Arc, LazyLock, Mutex},
    thread,
};

static TOOLS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tools.json")).expect("invalid built-in tool catalog")
});
static PATTERNS: LazyLock<Mutex<std::collections::HashMap<String, regex::Regex>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

#[allow(dead_code)]
pub enum Reply {
    Json(Value),
    Image { mime: String, data: String },
    Content(Vec<Value>),
}
impl Reply {
    fn result(self) -> Value {
        let content = match self {
            Self::Json(v) => vec![json!({"type":"text", "text": v.to_string()})],
            Self::Image { mime, data } => vec![json!({"type":"image","mimeType":mime,"data":data})],
            Self::Content(parts) => parts,
        };
        let mut result = json!({"isError":false});
        result["content"] = Value::Array(content);
        result
    }
}
type Handler = fn(&str, Value) -> Result<Reply, String>;

fn bounds(v: f64, rule: &Value, name: &str) -> Result<(), String> {
    for (key, bad) in [
        (
            "minimum",
            v < rule["minimum"].as_f64().unwrap_or(f64::NEG_INFINITY),
        ),
        (
            "maximum",
            v > rule["maximum"].as_f64().unwrap_or(f64::INFINITY),
        ),
        (
            "exclusiveMinimum",
            v <= rule["exclusiveMinimum"]
                .as_f64()
                .unwrap_or(f64::NEG_INFINITY),
        ),
        (
            "exclusiveMaximum",
            v >= rule["exclusiveMaximum"].as_f64().unwrap_or(f64::INFINITY),
        ),
    ] {
        if bad {
            return Err(format!("Invalid {name}: {key} {}", rule[key]));
        }
    }
    Ok(())
}
fn validate(v: &mut Value, rule: &Value, root: &Value, name: &str) -> Result<(), String> {
    if let Some(path) = rule["$ref"].as_str() {
        let sub = root
            .pointer(path.trim_start_matches('#'))
            .ok_or("Missing nested tool schema")?;
        return validate(v, sub, root, name);
    }
    if let Some(options) = rule["anyOf"].as_array() {
        for option in options {
            let mut candidate = v.clone();
            if validate(&mut candidate, option, root, name).is_ok() {
                *v = candidate;
                return Ok(());
            }
        }
        return Err(format!(
            "Invalid value for {name}. Check its type, format and limits."
        ));
    }
    if let Some(values) = rule["enum"].as_array() {
        if !values.contains(v) {
            return Err(format!("Unsupported option for {name}"));
        }
    }
    let invalid = || format!("Invalid value for {name} (expected {})", rule["type"]);
    match rule["type"].as_str() {
        Some("object") => {
            let o = v.as_object_mut().ok_or_else(invalid)?;
            let props = rule["properties"].as_object().ok_or("Invalid schema")?;
            if o.keys().any(|k| !props.contains_key(k)) {
                return Err(format!("Unknown field in {name}"));
            }
            for (k, sub) in props {
                if let Some(value) = o.get_mut(k) {
                    validate(value, sub, root, k)?;
                } else if let Some(default) = sub.get("default") {
                    o.insert(k.clone(), default.clone());
                } else if rule["required"]
                    .as_array()
                    .is_some_and(|required| required.iter().any(|x| x == k))
                {
                    return Err(format!("Missing required argument: {k}"));
                }
            }
        }
        Some("array") => {
            let list = v.as_array_mut().ok_or_else(invalid)?;
            if list.len() < rule["minItems"].as_u64().unwrap_or(0) as usize
                || list.len() > rule["maxItems"].as_u64().unwrap_or(128) as usize
            {
                return Err(invalid());
            }
            for value in list {
                validate(value, &rule["items"], root, name)?;
            }
        }
        Some("string") => {
            let s = v.as_str().ok_or_else(invalid)?;
            let length = s.chars().count() as u64;
            if s.contains('\0')
                || length < rule["minLength"].as_u64().unwrap_or(0)
                || length > rule["maxLength"].as_u64().unwrap_or(16384)
            {
                return Err(invalid());
            }
            if let Some(p) = rule["pattern"].as_str() {
                let mut patterns = PATTERNS.lock().unwrap();
                let regex = patterns
                    .entry(p.to_owned())
                    .or_insert_with(|| regex::Regex::new(p).unwrap());
                if !regex.is_match(s) {
                    return Err(invalid());
                }
            }
            if rule["format"] == "uuid" {
                *v = Value::String(
                    uuid::Uuid::parse_str(s)
                        .map_err(|_| format!("Expected a UUID for {name}"))?
                        .to_string(),
                );
            }
        }
        Some("integer") if v.is_i64() || v.is_u64() => bounds(v.as_f64().unwrap(), rule, name)?,
        Some("number") if v.is_number() => bounds(v.as_f64().unwrap(), rule, name)?,
        Some("boolean") if v.is_boolean() => {}
        Some("null") if v.is_null() => {}
        _ => return Err(invalid()),
    }
    Ok(())
}

fn call(params: &Value, handle: Handler) -> Result<Reply, String> {
    let name = params["name"].as_str().ok_or("Missing tool name")?;
    let schema = &TOOLS
        .iter()
        .find(|t| t["name"] == name)
        .ok_or("Unknown tool")?["inputSchema"];
    let mut args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    validate(&mut args, schema, schema, "arguments")?;
    handle(name, args)
}
fn send(id: &Value, body: Result<Value, (i64, &str)>) {
    let mut message = json!({"jsonrpc":"2.0","id":id});
    match body {
        Ok(result) => message["result"] = result,
        Err((code, msg)) => message["error"] = json!({"code":code,"message":msg}),
    }
    let mut bytes = serde_json::to_vec(&message).unwrap();
    bytes.push(b'\n');
    let mut out = io::stdout().lock();
    let _ = out.write_all(&bytes).and_then(|_| out.flush());
}
fn tool_error(error: String) -> Value {
    json!({"isError":true,"content":[{"type":"text","text":error}]})
}

pub fn serve(name: &str, version: &str, instructions: &str, handle: Handler) {
    // Bounded backpressure, independent of the number of concurrent client requests.
    let (tx, rx) = mpsc::sync_channel::<Value>(32);
    let queue = Arc::new(Mutex::new(rx));
    let mut workers = Vec::new();
    for _ in 0..6 {
        let queue = queue.clone();
        workers.push(thread::spawn(move || loop {
            let req = queue.lock().unwrap().recv();
            let Ok(req) = req else { break };
            let result = match std::panic::catch_unwind(|| call(&req["params"], handle)) {
                Ok(Ok(reply)) => reply.result(),
                Ok(Err(e)) => tool_error(e),
                Err(_) => {
                    tool_error("Internal tool error. Check the operation before retrying.".into())
                }
            };
            send(&req["id"], Ok(result));
        }));
    }
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            send(&Value::Null, Err((-32700, "Invalid JSON")));
            continue;
        };
        let Some(id) = req.get("id") else { continue };
        match req["method"].as_str().unwrap_or_default() {
            "initialize" => {
                let protocol = req["params"]["protocolVersion"]
                    .as_str()
                    .filter(|v| {
                        matches!(
                            *v,
                            "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
                        )
                    })
                    .unwrap_or("2025-11-25");
                send(
                    id,
                    Ok(
                        json!({"protocolVersion":protocol,"capabilities":{"tools":{"listChanged":false}},
                    "serverInfo":{"name":name,"version":version},"instructions":instructions}),
                    ),
                );
            }
            "tools/list" => send(id, Ok(json!({"tools":&*TOOLS}))),
            "tools/call" => {
                if tx.send(req).is_err() {
                    break;
                }
            }
            "ping" => send(id, Ok(json!({}))),
            "resources/list" => send(id, Ok(json!({"resources":[]}))),
            "resources/templates/list" => send(id, Ok(json!({"resourceTemplates":[]}))),
            "prompts/list" => send(id, Ok(json!({"prompts":[]}))),
            "shutdown" => {
                send(id, Ok(Value::Null));
                break;
            }
            _ => send(id, Err((-32601, "Method not found"))),
        }
    }
    drop(tx);
    for worker in workers {
        let _ = worker.join();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schemas_and_defaults() {
        let schema = json!({"type":"object","properties":{"enabled":{"type":"boolean","default":true},"limit":{"type":"integer","minimum":1}},"required":["limit"]});
        let mut args = json!({"limit":1});
        validate(&mut args, &schema, &schema, "test").unwrap();
        assert_eq!(args["enabled"], true);
        for mut bad in [
            json!({}),
            json!({"limit":0}),
            json!({"limit":1,"extra":false}),
            json!({"limit":1,"enabled":"false"}),
        ] {
            assert!(validate(&mut bad, &schema, &schema, "test").is_err());
        }
        assert!(TOOLS.iter().all(|t| t["inputSchema"]["type"] == "object"));
    }
}
