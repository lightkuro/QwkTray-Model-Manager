//! Ollama's API, for apps that know no other: each call is turned into the one the models' own servers understand, and the
//! answer back again. Its usual port (11434) can answer too, so such apps need no setting at all.
//!
//! What Ollama does and this doesn't: downloading, creating and deleting models (the tray's own business), filling in the
//! middle (`suffix`), and a smaller context: `num_ctx` is the least a model gets, never less than the tray has it at.

use super::*;

pub(super) const PORT: u16 = 11434;
/// Apps check it to know what they can ask for.
const VERSION: &str = "0.12.6";

/// Answer a call of Ollama's; None when it isn't one.
pub(super) fn route(hub: &Arc<Hub>, c: &mut TcpStream, req: &Request, path: &str, ask: &Ask) -> Option<(u16, String)> {
    let own_port = c.local_addr().is_ok_and(|a| a.port() == PORT);
    if path == "/" && own_port && req.method == "GET" {
        let t = "Ollama is running";
        let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{t}", page_headers(), t.len());
        return Some((200, String::new()));
    }
    let call = path.strip_prefix("/api/")?;
    let none = String::new();
    Some(match (req.method.as_str(), call) {
        ("GET", "version") => (respond(c, 200, &json!({ "version": VERSION })), none),
        ("GET", "tags") => (respond(c, 200, &json!({ "models": if hub.sends_all(ask) { models_there(hub, false) } else { models(hub, false) } })), none),
        ("GET", "ps") => (respond(c, 200, &json!({ "models": if hub.sends_all(ask) { models_there(hub, true) } else { models(hub, true) } })), none),
        ("POST", "show") => show(hub, c, &req.json(), hub.sends_all(ask)),
        ("POST", "chat") => talk(hub, c, req, ask, false),
        ("POST", "generate") => talk(hub, c, req, ask, true),
        ("POST", "embed") => embed(hub, c, &req.json(), ask, false),
        ("POST", "embeddings") => embed(hub, c, &req.json(), ask, true),
        // it's here already, or it can't be
        ("POST", "pull") => {
            let name = name_of(&req.json());
            match hub.named_text(&name) {
                Some(id) => (respond(c, 200, &json!({ "status": "success" })), id),
                None if hub.sends_all(ask) => match partner::info_there(hub, &name, false) {
                    Ok(v) => (respond(c, 200, &json!({ "status": "success" })), v["id"].as_str().unwrap_or("").into()),
                    Err((code, e)) => (fail(c, code, &e), none),
                },
                None => (fail(c, 404, &format!("{name} isn't on this PC: add models in QwkTray")), none),
            }
        }
        (_, "create" | "copy" | "delete" | "push") => (fail(c, 400, "models are managed in QwkTray"), none),
        _ => (fail(c, 404, "not a call QwkTray knows"), none),
    })
}

fn fail(c: &mut TcpStream, code: u16, why: &str) -> u16 {
    respond(c, code, &json!({ "error": why }))
}

fn name_of(b: &Value) -> String {
    b["model"].as_str().or(b["name"].as_str()).unwrap_or("").trim().to_string()
}

// ---- which models ---------------------------------------------------------------------------------------------

/// A model's name as Ollama's apps expect one: "name:tag", so without the "llama:" or "basalt:" the tray puts first.
fn shown(all: &[TextModel], id: &str) -> String {
    let short = plain(id);
    // another model goes by that too: a Strata preset, or one that's before it in the list
    let first = all.iter().find(|m| plain(&m.id).eq_ignore_ascii_case(short)).is_none_or(|m| m.id == id);
    let twice = short != id && (!first || all.iter().any(|m| m.id.eq_ignore_ascii_case(short)));
    format!("{}:latest", if twice { id } else { short })
}

/// Its file, when the tray knows it.
fn file_of(hub: &Hub, id: &str) -> Option<PathBuf> {
    let name = id.strip_prefix(crate::config::LLAMA_PREFIX)?;
    lock(&hub.settings).llama_models.iter().find(|m| m.name == name).map(|m| m.gguf.clone())
}

fn details(hub: &Hub, id: &str, file: Option<&Path>) -> Value {
    let arch = file.and_then(|f| hub.gguf_meta(f)).map(|m| m.arch).filter(|a| !a.is_empty()).unwrap_or(Engine::of(id).key().into());
    let name = file.and_then(|f| f.file_stem()).map(|s| s.to_string_lossy().to_string()).unwrap_or(id.into());
    json!({ "parent_model": "", "format": "gguf", "family": arch, "families": [arch], "parameter_size": told(&name, id, size_in), "quantization_level": told(&name, id, quant_in) })
}

/// What a file's name says, else what the model's own does (Jan calls every file "model.gguf").
fn told(file: &str, id: &str, f: fn(&str) -> String) -> String {
    Some(f(file)).filter(|t| !t.is_empty()).unwrap_or_else(|| f(id))
}

/// "35B" from a file's name ("Qwen4-35B-A3B-..."): the first whole part that says so.
fn size_in(name: &str) -> String {
    name.split(['-', '_', ' '])
        .map(|p| p.trim_start_matches(['E', 'e', 'A', 'a']))
        .find(|p| p.len() > 1 && p.ends_with(['B', 'b']) && p[..p.len() - 1].parse::<f64>().is_ok())
        .map(|p| p.to_ascii_uppercase())
        .unwrap_or_default()
}

/// "Q4_K_M" from a file's name.
fn quant_in(name: &str) -> String {
    name.split(['-', '.', ' '])
        .map(|p| p.to_ascii_uppercase())
        .find(|p| {
            let digits = p.strip_prefix("IQ").or(p.strip_prefix('Q')).map(|r| r.starts_with(|c: char| c.is_ascii_digit()));
            digits == Some(true) && p.len() <= 9 || matches!(p.as_str(), "F16" | "BF16" | "F32")
        })
        .unwrap_or_default()
}

/// Apps tell models apart by this; Ollama's is of the file, this one of the name (hashing 20 GB for it isn't worth it).
fn digest(id: &str) -> String {
    use std::hash::{Hash, Hasher};
    (0..4u8)
        .map(|i| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (i, id).hash(&mut h);
            format!("{:016x}", h.finish())
        })
        .collect()
}

fn models(hub: &Hub, loaded: bool) -> Vec<Value> {
    let text = lock(&hub.text).clone();
    let now = std::time::SystemTime::now();
    text.models
        .iter()
        .filter(|m| !loaded || (m.id == text.current && text.health == Some(Server::Ready)))
        .map(|m| {
            let file = file_of(hub, &m.id);
            let stat = file.as_deref().and_then(crate::files::stat);
            // a Strata preset is as old as its launch file
            let since = stat.map(|s| s.modified).or_else(|| {
                let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
                crate::files::stat(&local.join(format!(r"Strata\launch\{}.json", m.id))).map(|s| s.modified)
            });
            let gb = |g: f64| (g * (1u64 << 30) as f64) as u64;
            let size = stat.map(|s| s.len).unwrap_or(gb(m.vram + m.ram_all));
            let name = shown(&text.models, &m.id);
            let mut v = json!({ "name": name, "model": name, "size": size, "digest": digest(&m.id), "details": details(hub, &m.id, file.as_deref()) });
            if loaded {
                v["size"] = json!(gb(m.vram + m.ram_all));
                v["size_vram"] = json!(gb(m.vram));
                v["context_length"] = json!(m.ctx);
                v["expires_at"] = json!(stamp(now + Duration::from_secs(300)));
            } else {
                v["modified_at"] = json!(stamp(since.unwrap_or(std::time::UNIX_EPOCH)));
            }
            v
        })
        .collect()
}

/// The other PC's models, on a client.
fn models_there(hub: &Hub, loaded: bool) -> Vec<Value> {
    let gb = |g: f64| (g * (1u64 << 30) as f64) as u64;
    let now = std::time::SystemTime::now();
    partner::texts_there(hub)
        .into_iter()
        .filter(|m| !loaded || m.1)
        .map(|(id, _, vram, ram, ctx)| {
            let name = format!("{id}:latest");
            let mut v = json!({ "name": name, "model": name, "size": gb(vram + ram), "digest": digest(&id), "details": details(hub, &id, None) });
            if loaded {
                v["size_vram"] = json!(gb(vram));
                v["context_length"] = json!(ctx);
                v["expires_at"] = json!(stamp(now + Duration::from_secs(300)));
            } else {
                v["modified_at"] = json!(stamp(std::time::UNIX_EPOCH));
            }
            v
        })
        .collect()
}

fn show(hub: &Arc<Hub>, c: &mut TcpStream, b: &Value, there: bool) -> (u16, String) {
    let name = name_of(b);
    let (id, info) = if there {
        match partner::info_there(hub, name.strip_suffix(":latest").unwrap_or(&name), false) {
            Ok(v) => (v["id"].as_str().unwrap_or(&name).to_string(), v),
            Err((code, e)) => return (fail(c, code, &e), name),
        }
    } else {
        let Some(id) = hub.named_text(&name) else { return (fail(c, 404, &format!("model '{name}' not found")), String::new()) };
        let info = hub.info(&id).unwrap_or(Value::Null);
        (id, info)
    };
    let file = if there { None } else { file_of(hub, &id) };
    let meta = file.as_deref().and_then(|f| hub.gguf_meta(f));
    let mut can = vec!["completion"];
    // Strata's presets take tools; a llama.cpp model does when its chat template speaks of them
    if meta.as_ref().is_none_or(|m| m.chat_template.as_deref().is_some_and(|t| t.contains("tools"))) {
        can.push("tools");
    }
    if info["vision"] == true {
        can.push("vision");
    }
    if info["audio"] == true {
        can.push("audio");
    }
    if info["thinking"].as_str().is_some_and(|t| t != "none") {
        can.push("thinking");
    }
    let details = details(hub, &id, file.as_deref());
    let arch = details["family"].as_str().unwrap_or("strata").to_string();
    // the context it really has here, not what it was trained for: apps cut their history to it
    let ctx = info["ctx"].as_u64().or(info["max_ctx"].as_u64()).unwrap_or(0);
    let mut facts = serde_json::Map::new();
    facts.insert("general.architecture".into(), json!(arch));
    if ctx > 0 {
        facts.insert(format!("{arch}.context_length"), json!(ctx));
    }
    let v = json!({ "modelfile": "", "parameters": if ctx > 0 { format!("num_ctx {ctx}") } else { String::new() }, "template": "", "details": details,
                    "model_info": facts, "capabilities": can, "modified_at": stamp(std::time::SystemTime::now()) });
    (respond(c, 200, &v), id)
}

// ---- talking --------------------------------------------------------------------------------------------------

/// How a model's server is told whether to think.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Think {
    /// llama.cpp: a switch in the chat template
    Flag,
    /// Strata: reasoning_effort (off, low, high, xhigh)
    Effort,
    No,
}

fn is_zero(v: &Value) -> bool {
    v.as_f64() == Some(0.0) || v.as_str().is_some_and(|s| s.trim().trim_end_matches(|c: char| c.is_ascii_alphabetic()).parse::<f64>() == Ok(0.0))
}

fn talk(hub: &Arc<Hub>, c: &mut TcpStream, req: &Request, ask: &Ask, generate: bool) -> (u16, String) {
    let b = &req.json();
    if !b.is_object() {
        return (fail(c, 400, "the request isn't JSON"), String::new());
    }
    let name = name_of(b);
    // on a client, everything is about the other PC's model
    let far = if hub.sends_all(ask) {
        match partner::info_there(hub, &name, true) {
            Ok(v) => Some(v),
            Err((code, e)) => return (fail(c, code, &e), name),
        }
    } else {
        None
    };
    let id = match &far { Some(v) => v["id"].as_str().unwrap_or(&name).to_string(), None => hub.resolve_text(Some(&name)) };
    if id.is_empty() {
        return (fail(c, 404, &format!("model '{name}' not found")), id);
    }
    let ask = &Ask { ctx: if far.is_some() { None } else { hub.ctx_at_least(&id, b["options"]["num_ctx"].as_u64()) }, at_least: true, ..ask.clone() };
    let blank = |v: &Value| v.as_str().is_none_or(|s| s.is_empty());
    let empty = if generate { blank(&b["prompt"]) && b["images"].as_array().is_none_or(|a| a.is_empty()) } else { b["messages"].as_array().is_none_or(|a| a.is_empty()) };
    if empty {
        // "load it" or "unload it"
        let off = is_zero(&b["keep_alive"]);
        let r = if far.is_some() { Ok(()) } else if off { hub.unload(&id) } else { hub.acquire(&id, &Ask { full: true, ..ask.clone() }, &|| !client_gone(c)).map(drop) };
        return match r {
            Ok(()) => {
                let mut v = Shape::new(&name, generate).piece("", "");
                v["done"] = json!(true);
                v["done_reason"] = json!(if off { "unload" } else { "load" });
                (respond(c, 200, &v), id)
            }
            Err(e) => (fail(c, 503, &e), id),
        };
    }
    if !blank(&b["suffix"]) {
        return (fail(c, 400, &format!("{name} does not support insert")), id);
    }
    let think = match far.clone().or_else(|| hub.info(&id)).unwrap_or(Value::Null)["thinking"].as_str() {
        Some("strata-effort") => Think::Effort,
        Some("template-flag") => Think::Flag,
        _ => Think::No,
    };
    let mut body = to_openai(b, generate, think);
    let t0 = Instant::now();
    let path = if generate && b["raw"] == true { "/v1/completions" } else { "/v1/chat/completions" };
    let alive = || !client_gone(c);
    let other = if far.is_some() {
        match partner::sent(hub, &id, path, ask, &alive) {
            Ok(x) => Some(x),
            Err((499, _)) => return (499, id),
            Err((code, e)) => return (fail(c, code, &e), id),
        }
    } else {
        partner::connection(hub, req, path, &id, ask, &alive)
    };
    if let Some((s, there, pc, _away)) = other {
        body["model"] = json!(there);
        let mut shape = Shape::new(&name, generate);
        shape.load = t0.elapsed();
        shape.hush = b["think"] == false;
        return (relay_over(c, s, 0, path, &body, b["stream"] != false, shape), format!("{id} on {pc}"));
    }
    if Engine::of(&id) == Engine::Basalt {
        body["model"] = json!(plain(&id)); // it answers to that name only
    }
    let guard = match hub.acquire(&id, ask, &|| !client_gone(c)) {
        Ok(g) => g,
        Err(e) => return (fail(c, 503, &e), id),
    };
    if client_gone(c) {
        return (499, id);
    }
    let mut shape = Shape::new(&name, generate);
    shape.load = t0.elapsed();
    shape.hush = b["think"] == false;
    let st = relay(c, hub.port_of(&id).unwrap_or(0), path, &body, b["stream"] != false, shape);
    drop(guard);
    (st, id)
}

/// A picture's type from the start of its base64.
fn picture(b64: &str) -> String {
    if b64.starts_with("data:") {
        return b64.into();
    }
    let kind = if b64.starts_with("iVBOR") { "png" } else if b64.starts_with("R0lG") { "gif" } else if b64.starts_with("UklGR") { "webp" } else { "jpeg" };
    format!("data:image/{kind};base64,{b64}")
}

fn with_pictures(text: &str, images: &Value) -> Value {
    let pics: Vec<&str> = images.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if pics.is_empty() {
        return json!(text);
    }
    let mut parts = vec![json!({ "type": "text", "text": text })];
    parts.extend(pics.into_iter().map(|p| json!({ "type": "image_url", "image_url": { "url": picture(p) } })));
    json!(parts)
}

/// Ollama's request as the chat request the models' servers take.
fn to_openai(b: &Value, generate: bool, think: Think) -> Value {
    let mut out = json!({ "stream": true, "stream_options": { "include_usage": true } });
    if generate && b["raw"] == true {
        out["prompt"] = b["prompt"].clone();
    } else {
        let mut messages = vec![];
        if generate {
            if let Some(s) = b["system"].as_str().filter(|s| !s.is_empty()) {
                messages.push(json!({ "role": "system", "content": s }));
            }
            messages.push(json!({ "role": "user", "content": with_pictures(b["prompt"].as_str().unwrap_or(""), &b["images"]) }));
        } else {
            // Ollama ties a tool's result to its call by the tool's name; the servers want ids
            let mut calls = 0;
            let mut open: Vec<(String, String)> = vec![];
            for m in b["messages"].as_array().into_iter().flatten() {
                let role = m["role"].as_str().unwrap_or("user");
                let text = m["content"].as_str().unwrap_or("");
                let mut o = json!({ "role": role, "content": with_pictures(text, &m["images"]) });
                if role == "tool" {
                    let tool = m["tool_name"].as_str().or(m["name"].as_str()).unwrap_or("");
                    let at = open.iter().position(|(_, n)| n == tool).or((!open.is_empty()).then_some(0));
                    o["tool_call_id"] = m["tool_call_id"].as_str().map(str::to_string).or(at.map(|i| open.remove(i).0)).unwrap_or("call_0".into()).into();
                }
                let made: Vec<Value> = m["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| {
                        calls += 1;
                        let (id, f) = (t["id"].as_str().map(str::to_string).unwrap_or(format!("call_{calls}")), &t["function"]);
                        open.push((id.clone(), f["name"].as_str().unwrap_or("").into()));
                        let args = f["arguments"].as_str().map(str::to_string).unwrap_or_else(|| if f["arguments"].is_null() { "{}".into() } else { f["arguments"].to_string() });
                        json!({ "id": id, "type": "function", "function": { "name": f["name"], "arguments": args } })
                    })
                    .collect();
                if !made.is_empty() {
                    o["tool_calls"] = json!(made);
                }
                messages.push(o);
            }
            if b["tools"].as_array().is_some_and(|t| !t.is_empty()) {
                out["tools"] = b["tools"].clone();
            }
        }
        out["messages"] = json!(messages);
    }
    match &b["format"] {
        Value::String(s) if s == "json" => out["response_format"] = json!({ "type": "json_object" }),
        s @ Value::Object(_) => out["response_format"] = json!({ "type": "json_schema", "json_schema": { "name": "answer", "schema": s, "strict": true } }),
        _ => {}
    }
    let o = &b["options"];
    for (theirs, ours) in [("temperature", "temperature"), ("top_p", "top_p"), ("top_k", "top_k"), ("min_p", "min_p"), ("seed", "seed"), ("stop", "stop"),
                           ("repeat_penalty", "repeat_penalty"), ("presence_penalty", "presence_penalty"), ("frequency_penalty", "frequency_penalty")] {
        if !o[theirs].is_null() {
            out[ours] = o[theirs].clone();
        }
    }
    // -1 and -2 mean "no limit" there
    if let Some(n) = o["num_predict"].as_i64().filter(|n| *n > 0) {
        out["max_tokens"] = json!(n);
    }
    let level = match &b["think"] {
        Value::Bool(false) => Some("off"),
        Value::Bool(true) => Some("high"),
        Value::String(s) => Some(match s.as_str() { "low" => "low", "max" => "xhigh", _ => "high" }),
        _ => None,
    };
    match (think, level) {
        (Think::Effort, Some(l)) => out["reasoning_effort"] = json!(l),
        (Think::Flag, Some(l)) => out["chat_template_kwargs"] = json!({ "enable_thinking": l != "off" }),
        _ => {}
    }
    out
}

/// How an answer is written for this request, and what it adds up to.
struct Shape {
    name: String,
    generate: bool,
    /// thinking was turned off: leave out what comes anyway
    hush: bool,
    load: Duration,
    sent: Instant,
    first: Option<Instant>,
    pieces: u64,
    text: String,
    thinking: String,
    tools: Vec<(String, String)>,
    finish: Option<String>,
    usage: Value,
}

impl Shape {
    fn new(name: &str, generate: bool) -> Shape {
        Shape { name: name.into(), generate, hush: false, load: Duration::ZERO, sent: Instant::now(), first: None, pieces: 0, text: String::new(),
                thinking: String::new(), tools: vec![], finish: None, usage: Value::Null }
    }

    /// One line of an answer.
    fn piece(&self, text: &str, thinking: &str) -> Value {
        let mut v = json!({ "model": self.name, "created_at": stamp(std::time::SystemTime::now()) });
        if self.generate {
            v["response"] = json!(text);
            if !thinking.is_empty() {
                v["thinking"] = json!(thinking);
            }
        } else {
            v["message"] = json!({ "role": "assistant", "content": text });
            if !thinking.is_empty() {
                v["message"]["thinking"] = json!(thinking);
            }
        }
        v["done"] = json!(false);
        v
    }

    /// Take in one event of the server's; Some when there's a line to send on.
    fn take(&mut self, e: &Value) -> Option<Value> {
        if e["usage"].is_object() {
            self.usage = e["usage"].clone();
        }
        let ch = &e["choices"][0];
        if let Some(f) = ch["finish_reason"].as_str() {
            self.finish = Some(f.into());
        }
        let d = &ch["delta"];
        for t in d["tool_calls"].as_array().into_iter().flatten() {
            let i = t["index"].as_u64().unwrap_or(self.tools.len() as u64) as usize;
            if i > 100 {
                continue;
            }
            while self.tools.len() <= i {
                self.tools.push(Default::default());
            }
            self.tools[i].0 += t["function"]["name"].as_str().unwrap_or("");
            self.tools[i].1 += t["function"]["arguments"].as_str().unwrap_or("");
            self.first.get_or_insert_with(Instant::now);
        }
        let text = d["content"].as_str().or(ch["text"].as_str()).unwrap_or("");
        let thinking = d["reasoning_content"].as_str().or(d["reasoning"].as_str()).unwrap_or("");
        if text.is_empty() && thinking.is_empty() {
            return None;
        }
        self.first.get_or_insert_with(Instant::now);
        self.pieces += 1;
        self.text += text;
        let thinking = if self.hush { "" } else { thinking };
        self.thinking += thinking;
        (!text.is_empty() || !thinking.is_empty()).then(|| self.piece(text, thinking))
    }

    /// The tools it wants called, as Ollama has them: the arguments as an object.
    fn calls(&self) -> Option<Value> {
        let v: Vec<Value> = self
            .tools
            .iter()
            .filter(|t| !t.0.is_empty())
            .map(|(n, a)| json!({ "function": { "name": n, "arguments": serde_json::from_str::<Value>(a).ok().filter(Value::is_object).unwrap_or(json!({})) } }))
            .collect();
        (!v.is_empty()).then(|| json!(v))
    }

    /// The last line (`whole`: the only one).
    fn last(&self, whole: bool) -> Value {
        let mut v = if whole { self.piece(&self.text, &self.thinking) } else { self.piece("", "") };
        if let (true, false, Some(t)) = (whole, self.generate, self.calls()) {
            v["message"]["tool_calls"] = t;
        }
        let ns = |d: Duration| json!(d.as_nanos() as u64);
        let first = self.first.unwrap_or_else(Instant::now);
        v["done"] = json!(true);
        v["done_reason"] = json!(if self.finish.as_deref() == Some("length") { "length" } else { "stop" });
        v["total_duration"] = ns(self.load + self.sent.elapsed());
        v["load_duration"] = ns(self.load);
        v["prompt_eval_count"] = json!(self.usage["prompt_tokens"].as_u64().unwrap_or(0));
        v["prompt_eval_duration"] = ns(first.duration_since(self.sent));
        v["eval_count"] = json!(self.usage["completion_tokens"].as_u64().unwrap_or(self.pieces));
        v["eval_duration"] = ns(first.elapsed().max(Duration::from_nanos(1))); // apps divide by it
        v
    }
}

/// An answer's body, with the chunks HTTP may cut it into put together.
struct Body<R> {
    r: R,
    chunked: bool,
    left: usize,
    over: bool,
}

impl<R: BufRead> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.chunked {
            return self.r.read(buf);
        }
        if self.over || buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut l = String::new();
            self.r.read_line(&mut l)?;
            if l.trim().is_empty() {
                l.clear(); // the line that ends the chunk before
                self.r.read_line(&mut l)?;
            }
            self.left = usize::from_str_radix(l.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
            if self.left == 0 {
                self.over = true;
                return Ok(0);
            }
        }
        let n = self.left.min(buf.len());
        let n = self.r.read(&mut buf[..n])?;
        self.left -= n;
        self.over |= n == 0;
        Ok(n)
    }
}

/// Send the request on and write the answer back the way Ollama does: a JSON object a line, or one in all.
fn relay(c: &mut TcpStream, port: u16, path: &str, body: &Value, stream: bool, shape: Shape) -> u16 {
    let Ok(s) = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(5)) else {
        return fail(c, 502, "the model's server didn't answer");
    };
    relay_over(c, s, port, path, body, stream, shape)
}

fn relay_over(c: &mut TcpStream, mut s: TcpStream, port: u16, path: &str, body: &Value, stream: bool, mut shape: Shape) -> u16 {
    let _ = s.set_nodelay(true);
    let _ = c.set_nodelay(true);
    let text = body.to_string();
    shape.sent = Instant::now();
    if write!(s, "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len()).is_err() {
        return fail(c, 502, "the model's server closed the connection");
    }
    let mut r = BufReader::new(s);
    let mut line = String::new();
    let _ = r.read_line(&mut line);
    let Some(code) = line.split_whitespace().nth(1).and_then(|v| v.parse::<u16>().ok()) else {
        return fail(c, 502, "the model's server closed the connection");
    };
    let mut chunked = false;
    loop {
        line.clear();
        if r.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        let l = line.to_ascii_lowercase();
        chunked |= l.starts_with("transfer-encoding:") && l.contains("chunked");
    }
    let mut r = BufReader::new(Body { r, chunked, left: 0, over: false });
    if code != 200 {
        let mut t = vec![];
        let _ = (&mut r).take(64 << 10).read_to_end(&mut t);
        return fail(c, code, &why(&serde_json::from_slice(&t).unwrap_or(Value::Null)).unwrap_or(format!("the model's server answered HTTP {code}")));
    }
    if stream && write!(c, "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n{}Connection: close\r\n\r\n", page_headers()).is_err() {
        return 499;
    }
    let mut broke = None;
    loop {
        line.clear();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let Some(data) = line.trim_end().strip_prefix("data:").map(str::trim) else { continue };
        if data == "[DONE]" {
            shape.finish.get_or_insert("stop".into());
            break;
        }
        let Ok(e) = serde_json::from_str::<Value>(data) else { continue };
        if let Some(w) = why(&e) {
            broke = Some(w);
            break;
        }
        if let Some(v) = shape.take(&e) {
            if stream && writeln!(c, "{v}").is_err() {
                return 499; // the app went away: letting go of the connection tells the server to stop
            }
        }
    }
    if broke.is_none() && shape.finish.is_none() {
        broke = Some("the model's server stopped in the middle of the answer".into());
    }
    match (broke, stream) {
        (Some(w), true) => {
            let _ = writeln!(c, "{}", json!({ "error": w }));
            502
        }
        (Some(w), false) => fail(c, 502, &w),
        (None, true) => {
            if let (Some(t), false) = (shape.calls(), shape.generate) {
                let mut v = shape.piece("", "");
                v["message"]["tool_calls"] = t;
                let _ = writeln!(c, "{v}");
            }
            let _ = writeln!(c, "{}", shape.last(false));
            200
        }
        (None, false) => respond(c, 200, &shape.last(true)),
    }
}

/// The message of an error, in either server's way of putting it.
fn why(v: &Value) -> Option<String> {
    v["error"]["message"].as_str().or(v["error"].as_str()).map(|e| e.chars().take(400).collect())
}

fn embed(hub: &Arc<Hub>, c: &mut TcpStream, b: &Value, ask: &Ask, old: bool) -> (u16, String) {
    let (name, t0) = (name_of(b), Instant::now());
    let id = if hub.sends_all(ask) { name.clone() } else { hub.resolve_text(Some(&name)) };
    let input = if old { &b["prompt"] } else { &b["input"] };
    if id.is_empty() || input.is_null() {
        return (fail(c, 400, if id.is_empty() { "no text model is set up" } else { "there's no input" }), id);
    }
    let mut load = t0.elapsed();
    let (code, v, id) = if hub.sends_all(ask) {
        match partner::embeddings(hub, &name, input, ask, &|| !client_gone(c)) {
            Ok(x) => x,
            Err((499, _)) => return (499, id),
            Err((code, e)) => return (fail(c, code, &e), id),
        }
    } else {
        let guard = match hub.acquire(&id, ask, &|| !client_gone(c)) {
            Ok(g) => g,
            Err(e) => return (fail(c, 503, &e), id),
        };
        load = t0.elapsed();
        let body = json!({ "model": id, "input": input }).to_string();
        let r = fetch(hub.port_of(&id).unwrap_or(0), "POST", "/v1/embeddings", Some(body.as_bytes()), Duration::from_secs(300));
        drop(guard);
        let Some((code, out)) = r else { return (fail(c, 502, "the model's server didn't answer"), id) };
        (code, serde_json::from_slice(&out).unwrap_or(Value::Null), id)
    };
    let lists: Vec<Value> = v["data"].as_array().into_iter().flatten().map(|d| d["embedding"].clone()).filter(Value::is_array).collect();
    if code != 200 || lists.is_empty() {
        return (fail(c, if code == 200 { 502 } else { code }, &if matches!(code, 404 | 501) { None } else { why(&v) }.unwrap_or(format!("{name} can't make embeddings"))), id);
    }
    let ns = |d: Duration| d.as_nanos() as u64;
    let v = if old {
        json!({ "embedding": lists[0] })
    } else {
        json!({ "model": name, "embeddings": lists, "total_duration": ns(t0.elapsed()), "load_duration": ns(load), "prompt_eval_count": v["usage"]["prompt_tokens"].as_u64().unwrap_or(0) })
    };
    (respond(c, 200, &v), id)
}

/// 2026-12-22T18:55:14.123Z
fn stamp(t: std::time::SystemTime) -> String {
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let (days, s) = ((d.as_secs() / 86_400) as i64, d.as_secs() % 86_400);
    // days to a date (Howard Hinnant's civil_from_days)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + (month <= 2) as i64;
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z", s / 3600, s / 60 % 60, s % 60, d.subsec_millis())
}

// ---- its usual port ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub(super) struct Door {
    /// open while this is true
    open: Option<Arc<AtomicBool>>,
    /// taken by something else when last tried
    refused: Option<Instant>,
}

impl Hub {
    /// Answer on Ollama's usual port too, or stop doing so. Cheap when nothing changes.
    pub fn set_ollama(self: &Arc<Self>, want: bool) {
        let want = want && self.port() != 0 && !self.stop.load(Ordering::Relaxed);
        let mut d = lock(&self.ollama);
        if !want {
            d.refused = None;
            if let Some(open) = d.open.take() {
                open.store(false, Ordering::Relaxed);
                std::thread::spawn(|| {
                    // wake the listeners, so they see it
                    let _ = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], PORT)), Duration::from_millis(500));
                    let _ = TcpStream::connect_timeout(&SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, PORT)), Duration::from_millis(500));
                });
                crate::log("Ollama's port: closed");
            }
            return;
        }
        if d.open.is_some() || d.refused.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
            return;
        }
        let first = d.refused.is_none();
        match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], PORT))) {
            Ok(l) => {
                let open = Arc::new(AtomicBool::new(true));
                let six = TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, PORT)).ok();
                for l in [Some(l), six].into_iter().flatten() {
                    let (hub, open) = (self.clone(), open.clone());
                    std::thread::spawn(move || {
                        for conn in l.incoming() {
                            if !open.load(Ordering::Relaxed) {
                                break;
                            }
                            if let Ok(c) = conn {
                                crate::sys::keep_private(&c);
                                let h = hub.clone();
                                std::thread::spawn(move || handle(&h, c));
                            }
                        }
                    });
                }
                *d = Door { open: Some(open), refused: None };
                crate::log(&format!("answering as Ollama on http://127.0.0.1:{PORT}"));
            }
            Err(e) => {
                d.refused = Some(Instant::now());
                if first {
                    crate::log(&format!("Ollama's port {PORT} is taken ({e})"));
                }
            }
        }
    }

    /// (answering on Ollama's port, it's taken by something else)
    pub fn ollama_state(&self) -> (bool, bool) {
        let d = lock(&self.ollama);
        (d.open.is_some(), d.refused.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_as_the_servers_take_it() {
        let b = json!({
            "model": "m", "think": "medium", "format": { "type": "object" }, "tools": [{ "type": "function", "function": { "name": "w" } }],
            "options": { "temperature": 0.2, "num_predict": 64, "num_ctx": 2048, "stop": ["x"] },
            "messages": [
                { "role": "user", "content": "look", "images": ["iVBORw0"] },
                { "role": "assistant", "content": "", "tool_calls": [{ "function": { "name": "w", "arguments": { "city": "Oslo" } } }, { "function": { "name": "t", "arguments": {} } }] },
                { "role": "tool", "content": "noon", "tool_name": "t" },
                { "role": "tool", "content": "11 C", "tool_name": "w" },
            ]
        });
        let o = to_openai(&b, false, Think::Effort);
        let m = &o["messages"];
        assert_eq!(m[0]["content"][1]["image_url"]["url"], "data:image/png;base64,iVBORw0");
        assert_eq!(m[1]["tool_calls"][0], json!({ "id": "call_1", "type": "function", "function": { "name": "w", "arguments": "{\"city\":\"Oslo\"}" } }));
        assert_eq!((&m[2]["tool_call_id"], &m[3]["tool_call_id"]), (&json!("call_2"), &json!("call_1")), "by name, whatever the order");
        assert_eq!((&o["temperature"], &o["max_tokens"], &o["stop"], &o["reasoning_effort"]), (&json!(0.2), &json!(64), &json!(["x"]), &json!("high")));
        assert_eq!(o["response_format"]["json_schema"]["schema"], json!({ "type": "object" }));
        assert!(o.get("num_ctx").is_none() && o["tools"].is_array());
        let off = to_openai(&json!({ "messages": [], "think": false, "options": { "num_predict": -1 } }), false, Think::Flag);
        assert_eq!(off["chat_template_kwargs"], json!({ "enable_thinking": false }));
        assert!(off.get("max_tokens").is_none() && off.get("tools").is_none());
        let g = to_openai(&json!({ "prompt": "hi", "system": "be brief", "format": "json" }), true, Think::No);
        assert_eq!((&g["messages"][0]["role"], &g["messages"][1]["content"], &g["response_format"]["type"]), (&json!("system"), &json!("hi"), &json!("json_object")));
        assert_eq!(to_openai(&json!({ "prompt": "raw", "raw": true }), true, Think::No)["prompt"], "raw");
    }

    #[test]
    fn an_answer_as_ollama_writes_it() {
        let mut s = Shape::new("m:latest", false);
        assert!(s.take(&json!({ "choices": [{ "delta": { "role": "assistant", "content": null } }] })).is_none());
        assert_eq!(s.take(&json!({ "choices": [{ "delta": { "reasoning_content": "hm" } }] })).unwrap()["message"]["thinking"], "hm");
        let v = s.take(&json!({ "choices": [{ "delta": { "content": "Hel" } }] })).unwrap();
        assert_eq!((&v["message"]["content"], &v["done"], &v["model"]), (&json!("Hel"), &json!(false), &json!("m:latest")));
        s.take(&json!({ "choices": [{ "delta": { "content": "lo" } }] }));
        for d in [json!({ "index": 0, "id": "a", "function": { "name": "w", "arguments": "{\"ci" } }), json!({ "index": 0, "function": { "arguments": "ty\":\"Oslo\"}" } })] {
            assert!(s.take(&json!({ "choices": [{ "delta": { "tool_calls": [d] } }] })).is_none());
        }
        s.take(&json!({ "choices": [{ "delta": {}, "finish_reason": "length" }] }));
        s.take(&json!({ "choices": [], "usage": { "prompt_tokens": 5, "completion_tokens": 9 } }));
        let l = s.last(true);
        assert_eq!((&l["message"]["content"], &l["message"]["thinking"], &l["done"], &l["done_reason"], &l["prompt_eval_count"], &l["eval_count"]),
                   (&json!("Hello"), &json!("hm"), &json!(true), &json!("length"), &json!(5), &json!(9)));
        assert_eq!(l["message"]["tool_calls"], json!([{ "function": { "name": "w", "arguments": { "city": "Oslo" } } }]));
        assert_eq!(s.last(false)["message"]["content"], "");
        let mut q = Shape::new("m", true);
        q.hush = true;
        assert!(q.take(&json!({ "choices": [{ "delta": { "reasoning_content": "hm" } }] })).is_none());
        assert_eq!(q.take(&json!({ "choices": [{ "text": "raw" }] })).unwrap()["response"], "raw");
    }

    /// A stand-in server, and what an app reads through `relay`.
    fn through(answer: &'static str, stream: bool) -> String {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            let _ = read_request(&mut BufReader::new(crate::sys::clone_private(&s).unwrap()));
            for part in answer.as_bytes().chunks(7) {
                let _ = s.write_all(part);
            }
        });
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut app = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (mut c, _) = l.accept().unwrap();
        relay(&mut c, port, "/v1/chat/completions", &json!({}), stream, Shape::new("m", false));
        drop(c);
        let mut out = String::new();
        app.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn answers_come_through_in_chunks_or_whole() {
        const EVENTS: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"Hé\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"llo\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let plain: &'static str = Box::leak(format!("HTTP/1.1 200 OK\r\n\r\n{EVENTS}").into_boxed_str());
        // cut in the middle of a line, and of the é
        let (a, b) = EVENTS.as_bytes().split_at(EVENTS.find('é').unwrap() + 1);
        let mut raw = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n", a.len()).into_bytes();
        raw.extend_from_slice(a);
        raw.extend_from_slice(format!("\r\n{:x}\r\n", b.len()).as_bytes());
        raw.extend_from_slice(b);
        raw.extend_from_slice(b"\r\n0\r\n\r\n");
        // the stand-in sends bytes; as text they're only whole again once the chunks are joined
        let mut body = BufReader::new(Body { r: &raw[raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4..], chunked: true, left: 0, over: false });
        let mut t = String::new();
        body.read_to_string(&mut t).unwrap();
        assert_eq!(t, EVENTS);
        let out = through(plain, true);
        let lines: Vec<Value> = out.split("\r\n\r\n").nth(1).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(out.contains("application/x-ndjson"));
        assert_eq!((lines.len(), &lines[0]["message"]["content"], &lines[2]["done"]), (3, &json!("Hé"), &json!(true)));
        let one: Value = serde_json::from_str(through(plain, false).split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!((&one["message"]["content"], &one["done"]), (&json!("Héllo"), &json!(true)));
        assert!(through("HTTP/1.1 200 OK\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n", true).contains("{\"error\":"), "cut short isn't an answer");
        let e = through("HTTP/1.1 400 Bad\r\n\r\n{\"error\":{\"message\":\"too long\"}}", true);
        assert!(e.starts_with("HTTP/1.1 400") && e.ends_with("{\"error\":\"too long\"}"));
    }

    #[test]
    fn names_sizes_and_times() {
        assert_eq!((size_in("Qwen4-35B-A3B-UD-Q4_K_M"), quant_in("Qwen4-35B-A3B-UD-Q4_K_M")), ("35B".into(), "Q4_K_M".into()));
        assert_eq!((size_in("NVIDIA-Nemotron-3.5-Bolt-E4B-AD-IQ3_M"), quant_in("NVIDIA-Nemotron-3.5-Bolt-E4B-AD-IQ3_M")), ("4B".into(), "IQ3_M".into()));
        assert_eq!(told("model", "llama:Gemma4-12B-QAT-Q4_K_M", size_in), "12B");
        assert_eq!((size_in("my model"), quant_in("Qwen-model")), (String::new(), String::new()));
        assert_eq!(stamp(std::time::UNIX_EPOCH + Duration::from_millis(1_797_987_393_120)), "2026-12-23T00:56:33.120Z");
        assert_eq!(stamp(std::time::UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29T00:00:00.000Z");
        assert!(is_zero(&json!(0)) && is_zero(&json!("0s")) && !is_zero(&json!("5m")) && !is_zero(&Value::Null) && !is_zero(&json!(-1)));
        assert_eq!(digest("a").len(), 64);
        let m = |id: &str| TextModel { id: id.into(), label: id.into(), vram: 1.0, ram: 1.0, ram_all: 1.0, large: false, backend: "llama".into(), ctx: 0, aliases: vec![], cost: Default::default() };
        let all = [m("llama:a"), m("llama:b"), m("b")];
        assert_eq!([shown(&all, "llama:a"), shown(&all, "llama:b"), shown(&all, "b")], ["a:latest", "llama:b:latest", "b:latest"]);
    }
}
