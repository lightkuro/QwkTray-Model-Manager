//! `QwkTray.exe --mcp`: an MCP server over stdin/stdout, so Claude Desktop (or Claude Code) can make speech and
//! images with the local models. It's a thin client of the gateway on 127.0.0.1 and starts the tray if it isn't running.
//!
//! Off unless Settings › Claude allows it, and then only the models picked there are offered.
//! Speech and pictures are saved in the output folder (Speech, Images). Claude gets the path (and, unless Settings say
//! "paths only", the picture itself, which then becomes part of that Claude conversation).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{Paths, Settings};
use crate::gateway::{base64, fetch, unbase64};

type Out = Arc<Mutex<std::io::Stdout>>;

fn send(out: &Out, msg: &Value) {
    let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(o, "{msg}");
    let _ = o.flush();
}

pub fn run() {
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let id = msg.get("id").cloned();
        let method = msg["method"].as_str().unwrap_or("");
        let Some(id) = id else { continue }; // notifications need no answer
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "local-models", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Local text-to-speech and image models on this PC (via QwkTray). Large models swap others out of the GPU, so a call can take a while the first time.",
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools_for(&Access::read()) })),
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or("").to_string();
                let args = msg["params"]["arguments"].clone();
                let token = msg["params"]["_meta"]["progressToken"].clone();
                // a long call: tell the client it's still going, so it doesn't give up
                let done = Arc::new(AtomicBool::new(false));
                if !token.is_null() {
                    let (o, d, t) = (out.clone(), done.clone(), token.clone());
                    std::thread::spawn(move || {
                        let mut n = 0;
                        while !d.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_secs(5));
                            if d.load(Ordering::Relaxed) {
                                break;
                            }
                            n += 1;
                            send(&o, &json!({ "jsonrpc": "2.0", "method": "notifications/progress",
                                              "params": { "progressToken": t, "progress": n, "message": "working…" } }));
                        }
                    });
                }
                let r = call(&name, &args, &Access::read());
                done.store(true, Ordering::Relaxed);
                Ok(match r {
                    Ok(content) => json!({ "content": content }),
                    Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
                })
            }
            _ => Err(json!({ "code": -32601, "message": format!("unknown method {method}") })),
        };
        let reply = match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
        };
        send(&out, &reply);
    }
}

/// What Claude may use, from the tray's settings (read at each call, so a change applies at once).
struct Access {
    on: bool,
    models: Vec<String>,
    default_voice: String,
    out: PathBuf,
    paths_only: bool,
    /// (id, kind) of every model the gateway knows, when it answered
    known: Vec<(String, String)>,
}

impl Access {
    fn read() -> Access {
        let s = Settings::load(&Paths::discover().settings);
        let known = if s.mcp_enabled && s.ext("mcp") && s.gateway_port != 0 {
            fetch(s.gateway_port, "GET", "/v1/models?all=1", None, Duration::from_secs(5))
                .and_then(|(_, b)| serde_json::from_slice::<Value>(&b).ok())
                .map(|v| v["data"].as_array().into_iter().flatten().map(|m| (m["id"].as_str().unwrap_or("").to_string(), m["kind"].as_str().unwrap_or("").to_string())).collect())
                .unwrap_or_default()
        } else {
            vec![]
        };
        Access { on: s.mcp_enabled && s.ext("mcp") && s.ext("gateway"), models: s.mcp_models, default_voice: s.default_voice, out: s.output_dir, paths_only: s.mcp_images == "path", known }
    }

    fn allowed(&self, id: &str) -> bool {
        self.on && self.models.iter().any(|m| m == id)
    }

    /// Allowed models of a kind, in the gateway's order (only ones it knows, when it answered).
    fn of(&self, kind: &str) -> Vec<String> {
        if self.known.is_empty() {
            let guess = |id: &str| match id { "breeze" | "drama-3" => "voice", "comfyui" => "image", _ => "text" };
            return self.models.iter().filter(|m| self.on && guess(m) == kind).cloned().collect();
        }
        self.known.iter().filter(|(id, k)| k == kind && self.allowed(id)).map(|(id, _)| id.clone()).collect()
    }
}

fn tools_for(a: &Access) -> Value {
    if !a.on {
        return json!([]);
    }
    let all = tools();
    let voices = a.of("voice");
    let texts = a.of("text");
    let mut out = vec![];
    for mut t in all.as_array().cloned().unwrap_or_default() {
        match t["name"].as_str().unwrap_or("") {
            "generate_speech" if !voices.is_empty() => {
                t["inputSchema"]["properties"]["model"]["enum"] = json!(voices);
                let d = if voices.contains(&a.default_voice) { a.default_voice.clone() } else { voices[0].clone() };
                t["inputSchema"]["properties"]["model"]["description"] = json!(format!("Default {d}."));
                out.push(t);
            }
            "generate_image" if !a.of("image").is_empty() => out.push(t),
            "ask_local_model" if !texts.is_empty() => {
                t["inputSchema"]["properties"]["model"]["enum"] = json!(texts);
                out.push(t);
            }
            "list_models" | "unload_model" => out.push(t),
            _ => {}
        }
    }
    Value::Array(out)
}

fn tools() -> Value {
    json!([
        {
            "name": "generate_speech",
            "description": "Speak text with a local text-to-speech model and save it as a WAV file on this PC. breeze is fast (English and Mandarin); drama-3 is high quality and expressive (many languages, multi-speaker with <|speaker:0|> tags) but slower and needs the whole GPU, so it unloads other models first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "What to say." },
                    "model": { "type": "string", "enum": ["breeze", "drama-3"], "description": "Default breeze." },
                    "voice": { "type": "string", "description": "A saved voice id (breeze), if any." },
                    "instructions": { "type": "string", "description": "How to say it, e.g. 'calm, warm narrator' (breeze)." },
                    "play": { "type": "boolean", "description": "Also play it on this PC's speakers." }
                },
                "required": ["text"]
            }
        },
        {
            "name": "generate_image",
            "description": "Make an image with ComfyUI on this PC and save it as PNG. Uses the workflow set in QwkTray (or the one named). Image models need the whole GPU, so other models unload first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "negative_prompt": { "type": "string" },
                    "width": { "type": "integer", "minimum": 256, "maximum": 2048 },
                    "height": { "type": "integer", "minimum": 256, "maximum": 2048 },
                    "count": { "type": "integer", "minimum": 1, "maximum": 4 },
                    "seed": { "type": "integer" },
                    "steps": { "type": "integer", "minimum": 1, "maximum": 100 },
                    "workflow": { "type": "string", "description": "A workflow file name from the workflows folder, without .json." }
                },
                "required": ["prompt"]
            }
        },
        {
            "name": "ask_local_model",
            "description": "Ask a local text model on this PC. It runs here, but its answer becomes part of this chat. Switching to another text model, or to a large one, can take a while.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "model": { "type": "string" },
                    "system": { "type": "string", "description": "An optional system message." },
                    "max_tokens": { "type": "integer", "minimum": 1, "maximum": 8192 }
                },
                "required": ["prompt"]
            }
        },
        {
            "name": "list_models",
            "description": "The local models (text, voice, image): which are loaded, their policy, and which are large (loading one unloads the others).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "unload_model",
            "description": "Free a local model's GPU memory now.",
            "inputSchema": { "type": "object", "properties": { "model": { "type": "string" } }, "required": ["model"] }
        }
    ])
}

/// The gateway's port, starting the tray if nothing answers.
fn gateway() -> Result<u16, String> {
    let paths = Paths::discover();
    let port = Settings::load(&paths.settings).gateway_port;
    if port == 0 {
        return Err("The gateway is off (Settings › Extensions in QwkTray).".into());
    }
    let up = || fetch(port, "GET", "/health", None, Duration::from_secs(3)).map(|r| r.0 == 200).unwrap_or(false);
    if up() {
        return Ok(port);
    }
    let _ = crate::win::program(&paths.exe).spawn();
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(500));
        if up() {
            return Ok(port);
        }
    }
    Err("QwkTray isn't running and didn't start.".into())
}

fn post(port: u16, path: &str, body: &Value, secs: u64) -> Result<Vec<u8>, String> {
    match fetch(port, "POST", path, Some(body.to_string().as_bytes()), Duration::from_secs(secs)) {
        Some((200, b)) => Ok(b),
        Some((code, b)) => {
            let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            Err(v["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| format!("HTTP {code}: {}", String::from_utf8_lossy(&b).chars().take(300).collect::<String>())))
        }
        None => Err("The gateway didn't answer in time.".into()),
    }
}

fn folder(a: &Access, kind: &str) -> PathBuf {
    let d = a.out.join(kind);
    let _ = std::fs::create_dir_all(&d);
    d
}

fn stamp() -> String {
    let [year, month, day, hour, minute, second] = crate::win::now_parts();
    format!("{year:04}-{month:02}-{day:02} {hour:02}.{minute:02}.{second:02}")
}

fn call(name: &str, args: &Value, a: &Access) -> Result<Value, String> {
    if !a.on {
        return Err("Claude's access to the local models is off (QwkTray › Settings › Claude).".into());
    }
    match name {
        "list_models" => {
            let port = gateway()?;
            let (_, b) = fetch(port, "GET", "/v1/models?all=1", None, Duration::from_secs(20)).ok_or("The gateway didn't answer.")?;
            let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            let lines: Vec<String> = v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| a.allowed(m["id"].as_str().unwrap_or("")))
                .map(|m| format!("- {} ({}, {}{}{}, ~{} GB VRAM){}", m["id"].as_str().unwrap_or(""), m["kind"].as_str().unwrap_or(""),
                                 if m["loaded"].as_bool() == Some(true) { "loaded" } else { "not loaded" },
                                 if m["large"].as_bool() == Some(true) { ", large" } else { "" },
                                 if m["policy"].as_str() != Some("auto") { format!(", {}", m["policy"].as_str().unwrap_or("")) } else { String::new() },
                                 m["vram_gb"], if m["current"].as_bool() == Some(true) { " ← current text model" } else { "" }))
                .collect();
            Ok(json!([{ "type": "text", "text": lines.join("\n") }]))
        }
        "unload_model" => {
            let port = gateway()?;
            let m = args["model"].as_str().unwrap_or("");
            if !a.allowed(m) {
                return Err(format!("{m} isn't one of the models Claude may use."));
            }
            post(port, "/x/unload", &json!({ "model": m }), 120)?;
            Ok(json!([{ "type": "text", "text": format!("{m} unloaded.") }]))
        }
        "generate_speech" => {
            let text = args["text"].as_str().unwrap_or("").trim().to_string();
            if text.is_empty() {
                return Err("text is empty".into());
            }
            let port = gateway()?;
            let voices = a.of("voice");
            let model = match args["model"].as_str().filter(|m| !m.is_empty()) {
                Some(m) => m.to_string(),
                None if voices.contains(&a.default_voice) => a.default_voice.clone(),
                None => voices.first().cloned().ok_or("No voice model is allowed for Claude.")?,
            };
            if !voices.contains(&model) {
                return Err(format!("{model} isn't one of the voice models Claude may use ({}).", voices.join(", ")));
            }
            let mut body = json!({ "model": model, "input": text, "response_format": "wav" });
            for k in ["voice", "instructions"] {
                if let Some(v) = args[k].as_str().filter(|v| !v.is_empty()) {
                    body[k] = json!(v);
                }
            }
            let wav = post(port, "/v1/audio/speech", &body, 1800)?;
            if wav.len() < 44 {
                return Err("The voice model returned no audio.".into());
            }
            let path = folder(a, "Speech").join(format!("{} {model}.wav", stamp()));
            std::fs::write(&path, &wav).map_err(|e| format!("couldn't save {}: {e}", path.display()))?;
            let secs = wav_seconds(&wav);
            if args["play"].as_bool() == Some(true) {
                play(&path);
            }
            Ok(json!([{ "type": "text", "text": format!("Saved {:.1} s of speech to {}{}", secs, path.display(), if args["play"].as_bool() == Some(true) { " and played it." } else { "." }) }]))
        }
        "generate_image" => {
            let prompt = args["prompt"].as_str().unwrap_or("").trim().to_string();
            if prompt.is_empty() {
                return Err("prompt is empty".into());
            }
            if a.of("image").is_empty() {
                return Err("Images aren't allowed for Claude.".into());
            }
            let port = gateway()?;
            let w = args["width"].as_u64().unwrap_or(1024);
            let h = args["height"].as_u64().unwrap_or(1024);
            let mut body = json!({ "prompt": prompt, "size": format!("{w}x{h}"), "n": args["count"].as_u64().unwrap_or(1) });
            for k in ["negative_prompt", "workflow"] {
                if let Some(v) = args[k].as_str().filter(|v| !v.is_empty()) {
                    body[k] = json!(v);
                }
            }
            for k in ["seed", "steps"] {
                if let Some(v) = args[k].as_u64() {
                    body[k] = json!(v);
                }
            }
            let b = post(port, "/v1/images/generations", &body, 1800)?;
            let v: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
            let paths_only = a.paths_only;
            let dir = folder(a, "Images");
            let mut content = vec![];
            let mut saved = vec![];
            for (i, img) in v["data"].as_array().into_iter().flatten().enumerate() {
                let png = unbase64(img["b64_json"].as_str().unwrap_or(""));
                let path = dir.join(format!("{} {}.png", stamp(), i + 1));
                std::fs::write(&path, &png).map_err(|e| format!("couldn't save {}: {e}", path.display()))?;
                saved.push(path.display().to_string());
                if !paths_only {
                    content.push(json!({ "type": "image", "data": base64(&png), "mimeType": "image/png" }));
                }
            }
            content.insert(0, json!({ "type": "text", "text": format!("Saved (seed {}): {}", v["seed"], saved.join(", ")) }));
            Ok(Value::Array(content))
        }
        "ask_local_model" => {
            let prompt = args["prompt"].as_str().unwrap_or("").trim().to_string();
            if prompt.is_empty() {
                return Err("prompt is empty".into());
            }
            let texts = a.of("text");
            let port = gateway()?;
            let model = match args["model"].as_str().filter(|m| !m.is_empty()) {
                Some(m) => m.to_string(),
                None => {
                    // the panel's current text model when allowed, else the first allowed one
                    let cur = fetch(port, "GET", "/v1/models?all=1", None, Duration::from_secs(10))
                        .and_then(|(_, b)| serde_json::from_slice::<Value>(&b).ok())
                        .and_then(|v| v["data"].as_array().and_then(|d| d.iter().find(|m| m["current"] == true).and_then(|m| m["id"].as_str().map(str::to_string))));
                    cur.filter(|c| texts.contains(c)).or_else(|| texts.first().cloned()).ok_or("No text model is allowed for Claude.")?
                }
            };
            if !texts.contains(&model) {
                return Err(format!("{model} isn't one of the text models Claude may use ({}).", texts.join(", ")));
            }
            let mut messages = vec![];
            if let Some(sys) = args["system"].as_str().filter(|s| !s.is_empty()) {
                messages.push(json!({ "role": "system", "content": sys }));
            }
            messages.push(json!({ "role": "user", "content": prompt }));
            let mut body = json!({ "model": model, "messages": messages });
            if let Some(n) = args["max_tokens"].as_u64() {
                body["max_tokens"] = json!(n);
            }
            let b = post(port, "/v1/chat/completions", &body, 1800)?;
            let v: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
            let text = v["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string();
            Ok(json!([{ "type": "text", "text": if text.is_empty() { "(empty answer)".to_string() } else { text } }]))
        }
        _ => Err(format!("no tool called {name}")),
    }
}

/// Length of a PCM WAV from its header.
fn wav_seconds(w: &[u8]) -> f64 {
    if w.len() < 44 || &w[0..4] != b"RIFF" {
        return 0.0;
    }
    let rate = u32::from_le_bytes([w[28], w[29], w[30], w[31]]) as f64; // bytes per second
    let mut i = 12;
    while i + 8 <= w.len() {
        let size = u32::from_le_bytes([w[i + 4], w[i + 5], w[i + 6], w[i + 7]]) as usize;
        if &w[i..i + 4] == b"data" {
            let size = size.min(w.len() - i - 8);
            return if rate > 0.0 { size as f64 / rate } else { 0.0 };
        }
        i += 8 + size + (size & 1);
    }
    0.0
}

/// With whichever of these the desktop has.
#[cfg(unix)]
fn play(path: &Path) {
    use crate::win::CommandExt;
    use std::process::Stdio;
    let start = |p: &str| std::process::Command::new(p).arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(0).spawn().ok();
    if let Some(mut c) = ["pw-play", "paplay", "aplay"].into_iter().find_map(start) {
        std::thread::spawn(move || c.wait());
    }
}

#[cfg(windows)]
fn play(path: &Path) {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_NODEFAULT};
    let w = crate::win::wide(&path.display().to_string());
    unsafe {
        PlaySoundW(w.as_ptr(), std::ptr::null_mut(), SND_FILENAME | SND_ASYNC | SND_NODEFAULT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_length_from_its_header() {
        let mut w = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        w.extend(16u32.to_le_bytes());
        w.extend([1, 0, 1, 0]); // PCM, mono
        w.extend(24000u32.to_le_bytes());
        w.extend(48000u32.to_le_bytes()); // bytes per second
        w.extend([2, 0, 16, 0]);
        w.extend(b"data");
        w.extend(96000u32.to_le_bytes());
        w.extend(vec![0u8; 96000]);
        assert!((wav_seconds(&w) - 2.0).abs() < 1e-9);
    }

    #[test]
    fn every_tool_has_a_schema() {
        for t in tools().as_array().unwrap() {
            assert!(t["name"].is_string() && t["inputSchema"]["type"] == "object");
        }
    }
}
