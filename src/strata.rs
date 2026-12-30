//! Talking to Strata: its local HTTP server (health, telemetry, unload/load) and the hidden `strata` CLI.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

const NO_WINDOW: u32 = 0x0800_0000; // CREATE_NO_WINDOW

/// A minimal HTTP/1.0 request to 127.0.0.1 (no TLS, no keep-alive: all Strata needs locally).
fn request(port: u16, method: &str, path: &str, body: Option<&str>, timeout: Duration) -> Option<(u16, Value)> {
    let (code, payload) = raw(port, method, path, body, timeout)?;
    Some((code, serde_json::from_str(&payload).unwrap_or(Value::Null)))
}

/// The same, with the body as text (llama-server's /metrics is Prometheus text, not JSON).
pub fn raw(port: u16, method: &str, path: &str, body: Option<&str>, timeout: Duration) -> Option<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(400).min(timeout)).ok()?;
    s.set_read_timeout(Some(timeout)).ok()?;
    s.set_write_timeout(Some(timeout)).ok()?;
    let body = body.unwrap_or("");
    let head = if method == "POST" {
        format!("POST {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len())
    } else {
        format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n")
    };
    s.write_all(head.as_bytes()).ok()?;
    s.write_all(body.as_bytes()).ok()?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let (headers, payload) = text.split_once("\r\n\r\n")?;
    let code = headers.split_whitespace().nth(1)?.parse().ok()?;
    Some((code, payload.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Server {
    Down,
    Unloaded,
    Ready,
}

pub fn health(port: u16) -> Server {
    match request(port, "GET", "/health", None, Duration::from_millis(1500)) {
        Some((200, v)) if v["loaded"].as_bool() == Some(true) => Server::Ready,
        Some((200, _)) => Server::Unloaded,
        _ => Server::Down,
    }
}

/// The names of the models a running server has.
pub fn models(port: u16) -> Vec<String> {
    let said = request(port, "GET", "/v1/models", None, Duration::from_secs(3)).map(|(_, v)| v).unwrap_or_default();
    said["data"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str().map(str::to_string)).collect()
}

/// One finished request, as Strata's monitor records it.
#[derive(Clone, Default, Debug)]
pub struct Req {
    pub id: String,
    pub decode_tok_s: Option<f64>,
    /// share of expert lookups found in VRAM (the rest came over PCIe from RAM, or from disk)
    pub hit_rate: Option<f64>,
    /// MB of experts read from disk during the request: the sign of RAM thrashing
    pub file_mb: Option<f64>,
    pub context: u64,
    pub output_tokens: u64,
    /// when it started (unix seconds) and how long it took
    pub time: f64,
    pub duration_s: f64,
}

#[derive(Clone, Default, Debug)]
pub struct Metrics {
    pub live_tok_s: Option<f64>,
    pub ctx_now: Option<u64>,
    pub max_context: Option<u64>,
    pub running: i64,
    pub queued: i64,
    pub total_requests: i64,
    /// newest first
    pub requests: Vec<Req>,
    /// Strata's own reading of the first GPU (it runs NVML anyway)
    pub gpu: Option<crate::sys::Gpu>,
    /// MB/s read from disk while generating (experts paged in from disk: thrashing right now)
    pub disk_read_mb: f64,
    pub started: Option<f64>,
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// GET /metrics: what Strata's own Monitor page shows (no key needed on this computer).
pub fn metrics(port: u16) -> Option<Metrics> {
    let (code, v) = request(port, "GET", "/metrics", None, Duration::from_secs(2))?;
    if code != 200 {
        return None;
    }
    let live = &v["live"];
    let state = live["state"].as_str().unwrap_or("");
    let busy = matches!(state, "reading" | "generating");
    let requests = v["requests"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|r| Req {
                    id: r["id"].as_str().map(str::to_string).unwrap_or_else(|| r["time"].to_string()),
                    decode_tok_s: num(&r["decode_tok_s"]),
                    hit_rate: num(&r["hit_rate"]),
                    file_mb: num(&r["file_mb"]),
                    context: num(&r["prompt_total"]).or(num(&r["prompt_tokens"])).unwrap_or(0.0) as u64
                        + num(&r["output_tokens"]).unwrap_or(0.0) as u64,
                    output_tokens: num(&r["output_tokens"]).unwrap_or(0.0) as u64,
                    time: num(&r["time"]).unwrap_or(0.0),
                    duration_s: num(&r["duration_s"]).unwrap_or(0.0),
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Metrics {
        live_tok_s: num(&live["tok_s"]).filter(|_| state == "generating"),
        ctx_now: busy.then(|| {
            num(&live["prompt_total"]).or(num(&live["prompt_tokens"])).unwrap_or(0.0) as u64 + num(&live["generated"]).unwrap_or(0.0) as u64
        }),
        max_context: num(&v["engine"]["max_context"]).map(|c| c as u64),
        running: num(&live["running"]).map(|r| r as i64).unwrap_or(busy as i64),
        queued: num(&live["queued"]).unwrap_or(0.0) as i64,
        total_requests: num(&v["totals"]["requests"]).unwrap_or(0.0) as i64,
        requests,
        gpu: {
            // older servers list cards under "gpus"; this one reports the first card's figures flat
            let h = &v["hardware"];
            let g = &h["gpus"][0];
            let pick = |list: &str, flat: &str| num(&g[list]).or(num(&h[flat]));
            let gib = (1u64 << 30) as f64;
            let scale = |x: f64| if x > 1e6 { x / gib } else { x / 1024.0 }; // bytes, or MiB
            match (pick("mem_used", "gpu_mem_used"), pick("mem_total", "gpu_mem_total")) {
                (Some(u), Some(t)) if t > 0.0 => Some(crate::sys::Gpu {
                    used: scale(u),
                    total: scale(t),
                    temp: pick("temp", "gpu_temp").map(|t| t as u32),
                    hotspot: None,
                    util: pick("util", "gpu_util").map(|u| u as u32),
                }),
                _ => None,
            }
        },
        disk_read_mb: num(&v["hardware"]["disk_read_mb"]).filter(|_| state == "generating").unwrap_or(0.0),
        started: None,
    })
}

/// When this server started (unix seconds), from /v1/status.
pub fn started(port: u16) -> Option<f64> {
    let (code, v) = request(port, "GET", "/v1/status", None, Duration::from_secs(2))?;
    (code == 200).then(|| num(&v["started"])).flatten()
}

/// Free the model's VRAM now; the server stays up and loads it again on the next request.
/// Ok(()) when unloaded, Err(reason) otherwise (e.g. a request is running).
pub fn unload(port: u16) -> Result<(), String> {
    match request(port, "POST", "/v1/unload", Some("{}"), Duration::from_secs(30)) {
        Some((200, v)) => match v["status"].as_str() {
            Some("unloaded") | Some("not loaded") => Ok(()),
            Some("busy") => Err("The model is answering a request; try again when it's done.".into()),
            Some(other) => Err(format!("Strata said: {other}")),
            None => Ok(()),
        },
        Some((409, _)) | Some((503, _)) => Err("The model is answering a request; try again when it's done.".into()),
        Some((code, v)) => Err(v["error"]["message"].as_str().map(str::to_string).unwrap_or(format!("HTTP {code}"))),
        None => Err("Strata didn't answer.".into()),
    }
}

/// Set the thinking default every app gets (Strata's shared "Chat settings", kept by Strata between starts).
/// Other shared settings (temperature and so on, set from Strata's web page) are kept as they are.
pub fn set_thinking(port: u16, effort: Option<&str>, cap: u32) -> Result<(), String> {
    let t = Duration::from_secs(5);
    let mut d = match request(port, "GET", "/settings", None, t) {
        Some((200, v)) => v["defaults"].as_object().cloned().unwrap_or_default(),
        Some((code, _)) => return Err(format!("HTTP {code}")),
        None => return Err("Strata didn't answer.".into()),
    };
    d.remove("reasoning_effort");
    d.remove("reasoning_budget_tokens");
    if let Some(e) = effort {
        d.insert("reasoning_effort".into(), e.into());
    }
    if cap > 0 && effort != Some("off") {
        d.insert("reasoning_budget_tokens".into(), cap.into());
    }
    let body = if d.is_empty() { serde_json::json!({ "defaults": null }) } else { serde_json::json!({ "defaults": d }) };
    match request(port, "POST", "/settings", Some(&body.to_string()), t) {
        Some((200, _)) => Ok(()),
        Some((code, v)) => Err(v["error"]["message"].as_str().map(str::to_string).unwrap_or(format!("HTTP {code}"))),
        None => Err("Strata didn't answer.".into()),
    }
}

/// Load the model back into VRAM (waits until it's loaded).
pub fn load(port: u16) -> Result<(), String> {
    match request(port, "POST", "/v1/load", Some("{}"), Duration::from_secs(600)) {
        Some((200, _)) => Ok(()),
        Some((code, v)) => Err(v["error"]["message"].as_str().map(str::to_string).unwrap_or(format!("HTTP {code}"))),
        None => Err("Strata didn't answer.".into()),
    }
}

/// Run `strata <args>` with no window; its output goes to logs/last-<name>.log. Returns (success, last line).
pub fn run(strata: &Path, args: &[&str], log_dir: &Path, name: &str) -> (bool, String) {
    let log_path = log_dir.join(format!("last-{name}.log"));
    let header = format!("> strata {}\n", args.join(" "));
    let _ = std::fs::write(&log_path, &header);
    let file = std::fs::OpenOptions::new().append(true).open(&log_path);
    let (out, err) = match file.and_then(|f| Ok((f.try_clone()?, f))) {
        Ok((a, b)) => (Stdio::from(a), Stdio::from(b)),
        Err(_) => (Stdio::null(), Stdio::null()),
    };
    let status = Command::new("cmd.exe")
        .arg("/d")
        .arg("/c")
        .arg(strata)
        .args(args)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .creation_flags(NO_WINDOW)
        .status();
    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let last = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('>'))
        .last()
        .unwrap_or("no output")
        .chars()
        .take(200)
        .collect();
    crate::log(&format!("strata {} -> {:?}", args.join(" "), status.as_ref().map(|s| s.code())));
    (status.map(|s| s.success()).unwrap_or(false), last)
}

/// Strata's current idle unload for the preset, in minutes (0: never).
pub fn idle_unload_min(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(s.trim_start_matches('\u{feff}')).ok())
        .and_then(|v| v.get("idle_unload_s").and_then(Value::as_f64))
        .map(|s| (s / 60.0).round() as u32)
        .unwrap_or(0)
}

/// Set (Some) or remove (None) one key in Strata's launch config for this preset; returns its previous value.
/// Used for "lazy_load", one of the settings Strata's own Settings page writes there and the next launch carries.
pub fn set_config_key(path: &Path, key: &str, value: Option<Value>) -> Result<Option<Value>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let mut cfg: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("{}: {e}", path.display()))?;
    let obj = cfg.as_object_mut().ok_or("the launch config isn't a JSON object")?;
    let prev = match value {
        Some(v) => obj.insert(key.to_string(), v),
        None => obj.shift_remove(key),
    };
    let tmp = path.with_extension("json.qwentray");
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, serde_json::ser::PrettyFormatter::with_indent(b" "));
    serde::Serialize::serialize(&cfg, &mut ser).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, out).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(prev)
}
