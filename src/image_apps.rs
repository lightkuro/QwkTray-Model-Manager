//! Image apps the user already runs, reached at their own address on this PC: SwarmUI, and anything with OpenAI's image
//! calls. (ComfyUI, which the gateway drives with workflow files, can be added by address too.) Nothing is installed in
//! them and none of their files are read. The user starts and closes them, or picks the file that starts one: then the
//! tray runs that when the app is needed, and closes what it started (see services.rs).
//!
//! Each kind answers the same questions: is it up and busy, which models it has, make a picture, stop it, free the GPU.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use crate::gateway::{fetch, parse_response, unbase64};
use crate::services::State;

pub const COMFY: &str = "comfy";
pub const SWARM: &str = "swarm";
pub const OPENAI: &str = "openai-image";

/// kind, name, its usual port
pub const KINDS: [(&str, &str, u16); 3] = [(COMFY, "ComfyUI", 8188), (SWARM, "SwarmUI", 7801), (OPENAI, "OpenAI-compatible", 8000)];

pub fn name_of(kind: &str) -> &'static str {
    KINDS.iter().find(|k| k.0 == kind).map(|k| k.1).unwrap_or("Image app")
}

/// The port in what was typed: "7801", "localhost:7801", "http://127.0.0.1:7801/". Only this PC.
pub fn parse_address(text: &str) -> Result<u16, String> {
    let t = text.trim().trim_end_matches('/');
    let t = t.strip_prefix("http://").unwrap_or(t);
    if t.starts_with("https://") {
        return Err("Use its http:// address on this PC".into());
    }
    let t = t.split('/').next().unwrap_or("");
    let (host, port) = t.rsplit_once(':').unwrap_or(("127.0.0.1", t));
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "0.0.0.0") {
        return Err("Only apps on this PC, for now".into());
    }
    port.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| "Type its address, like http://127.0.0.1:7801".into())
}

/// What a picture needs, whichever app makes it.
#[derive(Clone, Debug, Default)]
pub struct Picture {
    pub prompt: String,
    pub negative: String,
    pub width: u32,
    pub height: u32,
    pub seed: u64,
    pub steps: Option<u64>,
    pub guidance: Option<f64>,
    pub n: u64,
    /// one of the app's models; None: the one it has loaded, else its first
    pub model: Option<String>,
}

fn call(port: u16, method: &str, path: &str, body: Option<&Value>, secs: u64) -> Option<(u16, Value)> {
    let text = body.map(|b| b.to_string());
    let (code, out) = fetch(port, method, path, text.as_ref().map(|t| t.as_bytes()), Duration::from_secs(secs))?;
    Some((code, serde_json::from_slice(&out).unwrap_or(Value::Null)))
}

// ---- SwarmUI: POST /API/<Route> with a session id (docs/API.md in its repository) ----

/// The session used for looking (status, models); each picture gets its own, so stopping one stops only that.
static LOOK: Mutex<Option<HashMap<u16, String>>> = Mutex::new(None);

fn swarm_session(port: u16) -> Result<String, String> {
    match call(port, "POST", "/API/GetNewSession", Some(&json!({})), 10) {
        Some((200, v)) if v["session_id"].is_string() => Ok(v["session_id"].as_str().unwrap_or("").to_string()),
        Some((_, v)) => Err(swarm_error(&v).unwrap_or_else(|| "it didn't start a session (does it need a sign-in?)".into())),
        None => Err("nothing answered there".into()),
    }
}

fn swarm_error(v: &Value) -> Option<String> {
    v["error"].as_str().or(v["error_id"].as_str()).map(|e| e.chars().take(200).collect())
}

/// A route with the looking session, which is renewed when SwarmUI has forgotten it.
fn swarm(port: u16, route: &str, mut body: Value, secs: u64) -> Result<Value, String> {
    for fresh in [false, true] {
        let known = LOOK.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&port).cloned()).filter(|_| !fresh);
        let id = match known {
            Some(id) => id,
            None => {
                let id = swarm_session(port)?;
                LOOK.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(port, id.clone());
                id
            }
        };
        body["session_id"] = json!(id);
        match call(port, "POST", &format!("/API/{route}"), Some(&body), secs) {
            Some((_, v)) if v["error_id"] == "invalid_session_id" => continue,
            Some((_, v)) => return swarm_error(&v).map_or(Ok(v), Err),
            None => return Err("nothing answered there".into()),
        }
    }
    Err("it keeps refusing the session".into())
}

fn names(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|m| m["name"].as_str().or(m["id"].as_str())).map(String::from).collect()
}

pub fn state(kind: &str, port: u16) -> State {
    match kind {
        SWARM => {
            let Ok(v) = swarm(port, "GetCurrentStatus", json!({}), 3) else { return State::default() };
            let n = |k: &str| v["status"][k].as_i64().unwrap_or(0);
            let busy = n("waiting_gens") + n("live_gens") + n("loading_models") > 0;
            let loaded = busy || swarm(port, "ListLoadedModels", json!({}), 3).is_ok_and(|v| !names(&v["models"]).is_empty());
            State { up: true, loaded, busy }
        }
        // it doesn't say whether a model is in memory: the gateway keeps track, as with ComfyUI
        _ => State { up: call(port, "GET", "/v1/models", None, 3).is_some_and(|(c, _)| c == 200), ..Default::default() },
    }
}

/// The models it can make pictures with (at most 200).
pub fn models(kind: &str, port: u16) -> Result<Vec<String>, String> {
    let mut m = match kind {
        SWARM => names(&swarm(port, "ListModels", json!({ "path": "", "depth": 6, "subtype": "Stable-Diffusion" }), 15)?["files"]),
        OPENAI => match call(port, "GET", "/v1/models", None, 8) {
            Some((200, v)) if v["data"].is_array() => names(&v["data"]),
            Some((c, _)) => return Err(format!("it answered, but not like an OpenAI-compatible app (HTTP {c})")),
            None => return Err("nothing answered there".into()),
        },
        _ => vec![],
    };
    m.truncate(200);
    Ok(m)
}

/// The Test button: what's at that address, in a few words.
pub fn test(kind: &str, port: u16) -> Result<String, String> {
    let count = |n: usize| format!("{n} model{}", if n == 1 { "" } else { "s" });
    match kind {
        COMFY => match call(port, "GET", "/system_stats", None, 5) {
            Some((200, v)) if v["system"].is_object() => Ok(match v["system"]["comfyui_version"].as_str() {
                Some(ver) => format!("ComfyUI {} answered", ver.chars().take(20).collect::<String>()),
                None => "ComfyUI answered".into(),
            }),
            Some(_) => Err("something answered, but it isn't ComfyUI".into()),
            None => Err("nothing answered there: is it running?".into()),
        },
        SWARM => {
            LOOK.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).remove(&port);
            Ok(format!("SwarmUI answered: {}", count(models(kind, port)?.len())))
        }
        OPENAI => Ok(format!("It answered: {}", count(models(kind, port)?.len()))),
        _ => Err("unknown kind".into()),
    }
}

/// What its start file is given when the pack has no arguments: no window or browser page of its own.
pub fn start_args(kind: &str) -> Vec<String> {
    if kind == SWARM { vec!["--launch_mode".into(), "none".into()] } else { vec![] }
}

/// It answers before it can draw: SwarmUI is still starting its backends.
pub fn starting(kind: &str, port: u16) -> bool {
    kind == SWARM && swarm(port, "GetCurrentStatus", json!({}), 5).is_ok_and(|v| v["backend_status"]["any_loading"] == true)
}

/// Ask it to close, when it has a way for that.
pub fn close(kind: &str, port: u16) -> bool {
    kind == SWARM && swarm(port, "ShutdownServer", json!({}), 10).is_ok_and(|v| v["success"] == true)
}

/// Have it let go of the GPU. OpenAI's calls have nothing for that.
pub fn free(kind: &str, port: u16) -> Result<(), String> {
    match kind {
        SWARM => swarm(port, "FreeBackendMemory", json!({ "system_ram": false, "backend": "all" }), 60).map(drop),
        _ => Ok(()),
    }
}

/// POST and wait for the whole answer, checking `alive` meanwhile: when it turns false, `stop` runs and the connection
/// is closed.
fn post_while(port: u16, path: &str, body: &Value, alive: &dyn Fn() -> bool, stop: &dyn Fn()) -> Result<(u16, Vec<u8>), (u16, String)> {
    let gone = |_| (502, "the image app didn't answer".to_string());
    let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(3)).map_err(gone)?;
    let text = body.to_string();
    s.write_all(format!("POST {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}", text.len()).as_bytes()).map_err(gone)?;
    let mut r = crate::sys::clone_private(&s).map_err(gone)?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = vec![];
        let ok = r.read_to_end(&mut buf).is_ok();
        let _ = tx.send(ok.then_some(buf));
    });
    let mut left = 15 * 60 * 4;
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Some(buf)) => return parse_response(&buf).ok_or((502, "the image app closed the connection".into())),
            Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => return Err((502, "the image app closed the connection".into())),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        left -= 1;
        let up = alive();
        if !up || left <= 0 {
            stop();
            // the GPU is free once it has really stopped: it answers then
            let _ = rx.recv_timeout(Duration::from_secs(20));
            let _ = s.shutdown(Shutdown::Both);
            return Err(if up { (504, "the picture took over 15 minutes".into()) } else { (499, "cancelled".into()) });
        }
    }
}

/// Make pictures. `alive` turning false stops them.
pub fn make(kind: &str, port: u16, p: &Picture, alive: &dyn Fn() -> bool) -> Result<Vec<Vec<u8>>, (u16, String)> {
    let mut out = vec![];
    match kind {
        SWARM => {
            let model = match &p.model {
                Some(m) => m.clone(),
                None => {
                    let loaded = swarm(port, "ListLoadedModels", json!({}), 5).map(|v| names(&v["models"])).unwrap_or_default();
                    loaded.into_iter().next().or_else(|| models(kind, port).ok()?.into_iter().next()).ok_or((503, "SwarmUI has no image model yet".to_string()))?
                }
            };
            let session = swarm_session(port).map_err(|e| (502, format!("SwarmUI: {e}")))?;
            let mut body = json!({ "session_id": session, "images": p.n.max(1), "prompt": p.prompt, "negativeprompt": p.negative, "model": model,
                                   "width": p.width, "height": p.height, "seed": p.seed.min(i64::MAX as u64), "donotsave": true });
            if let Some(s) = p.steps {
                body["steps"] = json!(s);
            }
            if let Some(g) = p.guidance {
                body["cfgscale"] = json!(g);
            }
            let stop = || {
                let _ = call(port, "POST", "/API/InterruptAll", Some(&json!({ "session_id": session, "other_sessions": false })), 10);
            };
            let (_, raw) = post_while(port, "/API/GenerateText2Image", &body, alive, &stop)?;
            let v: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            if let Some(e) = swarm_error(&v) {
                return Err((502, format!("SwarmUI: {e}")));
            }
            for i in v["images"].as_array().into_iter().flatten().filter_map(|i| i.as_str().or(i["image"].as_str())) {
                out.extend(picture_at(port, i));
            }
        }
        _ => {
            let mut body = json!({ "prompt": p.prompt, "n": p.n.max(1), "size": format!("{}x{}", p.width, p.height), "response_format": "b64_json", "seed": p.seed });
            if let Some(m) = &p.model {
                body["model"] = json!(m);
            }
            if !p.negative.is_empty() {
                body["negative_prompt"] = json!(p.negative);
            }
            if let Some(s) = p.steps {
                body["steps"] = json!(s);
            }
            if let Some(g) = p.guidance {
                body["guidance"] = json!(g);
            }
            let (code, raw) = post_while(port, "/v1/images/generations", &body, alive, &|| {})?;
            let v: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            if code != 200 {
                let why = v["error"]["message"].as_str().or(v["error"].as_str()).or(v["detail"].as_str()).unwrap_or("no reason given");
                return Err((502, format!("the image app refused (HTTP {code}): {}", why.chars().take(200).collect::<String>())));
            }
            for d in v["data"].as_array().into_iter().flatten() {
                match (d["b64_json"].as_str(), d["url"].as_str()) {
                    (Some(b), _) => out.push(unbase64(b)),
                    (None, Some(u)) => out.extend(picture_at(port, u)),
                    _ => {}
                }
            }
        }
    }
    out.retain(|b| !b.is_empty());
    if out.is_empty() { Err((502, format!("{} finished without a picture", name_of(kind)))) } else { Ok(out) }
}

/// A picture given as data, or as a path on that same app. Never fetched from anywhere else.
fn picture_at(port: u16, s: &str) -> Option<Vec<u8>> {
    if let Some(d) = s.strip_prefix("data:") {
        return Some(unbase64(d.split_once("base64,")?.1));
    }
    let path = [format!("http://127.0.0.1:{port}/"), format!("http://localhost:{port}/")].iter().find_map(|h| s.strip_prefix(h.as_str())).unwrap_or(s);
    if path.contains("://") || path.contains(['\r', '\n']) {
        return None;
    }
    // file names have spaces in them
    let path: String = path.trim_start_matches('/').bytes().map(|b| if b.is_ascii_alphanumeric() || b"/-_.~%?=&+,()!".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    fetch(port, "GET", &format!("/{path}"), None, Duration::from_secs(60)).filter(|(c, _)| *c == 200).map(|(_, b)| b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{base64, read_request};
    use std::io::BufReader;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::Instant;

    /// A stand-in app: answers each request with what `f` returns for (method, path, body).
    fn stand_in(f: impl Fn(&str, &str, &Value) -> (u16, Vec<u8>) + Send + Sync + 'static) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let f = Arc::new(f);
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let f = f.clone();
                std::thread::spawn(move || {
                    let mut c = c;
                    let Ok(r) = read_request(&mut BufReader::new(crate::sys::clone_private(&c).unwrap())) else { return };
                    let (code, body) = f(&r.method, &r.target, &serde_json::from_slice(&r.body).unwrap_or(Value::Null));
                    let _ = write!(c, "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = c.write_all(&body);
                });
            }
        });
        port
    }
    fn j(v: Value) -> (u16, Vec<u8>) {
        (200, v.to_string().into_bytes())
    }
    fn pic() -> Picture {
        Picture { prompt: "a cat".into(), width: 512, height: 768, seed: 7, n: 1, steps: Some(8), ..Default::default() }
    }

    #[test]
    fn addresses_are_this_pc_only() {
        assert_eq!(parse_address("7801"), Ok(7801));
        assert_eq!(parse_address(" http://localhost:7801/ "), Ok(7801));
        assert_eq!(parse_address("127.0.0.1:8188/sub"), Ok(8188));
        for bad in ["", "abc", "0", "http://192.168.1.5:7801", "example.com:80", "https://127.0.0.1:1", "http://evil.test"] {
            assert!(parse_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn swarmui_as_its_docs_describe_it() {
        let sessions = Arc::new(AtomicU32::new(0));
        let forget = Arc::new(AtomicBool::new(false));
        let (s2, f2) = (sessions.clone(), forget.clone());
        let port = stand_in(move |m, path, b| match (m, path) {
            ("POST", "/API/GetNewSession") => j(json!({ "session_id": format!("S{}", s2.fetch_add(1, Ordering::SeqCst)), "user_id": "local" })),
            _ if m == "POST" && f2.swap(false, Ordering::SeqCst) => j(json!({ "error_id": "invalid_session_id", "error": "Invalid session" })),
            ("POST", "/API/ListModels") if b["session_id"].is_string() => j(json!({ "folders": [], "files": [{ "name": "Official/sdxl" }, { "name": "flux" }] })),
            ("POST", "/API/ListLoadedModels") => j(json!({ "models": [{ "name": "flux" }] })),
            ("POST", "/API/GetCurrentStatus") => j(json!({ "status": { "waiting_gens": 0, "live_gens": 1, "loading_models": 0 } })),
            ("POST", "/API/GenerateText2Image") => {
                assert_eq!((b["prompt"].as_str(), b["model"].as_str(), b["width"].as_u64(), b["height"].as_u64(), b["seed"].as_u64(), b["steps"].as_u64(), b["donotsave"].as_bool()),
                           (Some("a cat"), Some("flux"), Some(512), Some(768), Some(7), Some(8), Some(true)));
                j(json!({ "images": ["View/local/raw/a cat-1.png", format!("data:image/png;base64,{}", base64(b"INLINE"))] }))
            }
            ("GET", "/View/local/raw/a%20cat-1.png") => (200, b"FILE".to_vec()),
            ("POST", "/API/FreeBackendMemory") => j(json!({ "result": true, "count": 1 })),
            _ => (404, vec![]),
        });
        assert_eq!(test(SWARM, port), Ok("SwarmUI answered: 2 models".into()));
        assert_eq!(state(SWARM, port), State { up: true, loaded: true, busy: true });
        assert_eq!(make(SWARM, port, &pic(), &|| true).unwrap(), vec![b"FILE".to_vec(), b"INLINE".to_vec()]);
        // it was restarted and forgot the session: a new one is started without anyone noticing
        forget.store(true, Ordering::SeqCst);
        assert_eq!(models(SWARM, port).unwrap().len(), 2);
        assert!(free(SWARM, port).is_ok());
    }

    #[test]
    fn stopping_a_swarmui_picture_stops_only_that_one() {
        let stopped = Arc::new(Mutex::new(Value::Null));
        let st = stopped.clone();
        let port = stand_in(move |_, path, b| match path {
            "/API/GetNewSession" => j(json!({ "session_id": "MINE" })),
            "/API/InterruptAll" => {
                *st.lock().unwrap() = b.clone();
                j(json!({ "success": true }))
            }
            "/API/GenerateText2Image" => {
                let t = Instant::now();
                while st.lock().unwrap().is_null() && t.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                j(json!({ "images": [] }))
            }
            _ => (404, vec![]),
        });
        let t = Instant::now();
        let r = make(SWARM, port, &Picture { model: Some("flux".into()), ..pic() }, &|| t.elapsed() < Duration::from_millis(400));
        assert_eq!(r.unwrap_err().0, 499);
        assert!(t.elapsed() < Duration::from_secs(5));
        assert_eq!(*stopped.lock().unwrap(), json!({ "session_id": "MINE", "other_sessions": false }));
    }

    #[test]
    fn openai_compatible_apps() {
        let port = stand_in(|m, path, b| match (m, path) {
            ("GET", "/v1/models") => j(json!({ "object": "list", "data": [{ "id": "z-image" }] })),
            ("POST", "/v1/images/generations") if b["model"] == "bad" => (400, json!({ "error": { "message": "no such model" } }).to_string().into_bytes()),
            ("POST", "/v1/images/generations") => {
                assert_eq!((b["size"].as_str(), b["response_format"].as_str()), (Some("512x768"), Some("b64_json")));
                j(json!({ "data": [{ "b64_json": base64(b"ONE") }, { "url": "http://evil.test/x.png" }] }))
            }
            _ => (404, vec![]),
        });
        assert_eq!(test(OPENAI, port), Ok("It answered: 1 model".into()));
        assert_eq!(make(OPENAI, port, &pic(), &|| true).unwrap(), vec![b"ONE".to_vec()], "a picture elsewhere is never fetched");
        let e = make(OPENAI, port, &Picture { model: Some("bad".into()), ..pic() }, &|| true).unwrap_err();
        assert!(e.1.contains("no such model"));
        assert!(test(COMFY, port).unwrap_err().contains("isn't ComfyUI"));
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(test(SWARM, closed).unwrap_err().contains("nothing answered"));
    }
}
