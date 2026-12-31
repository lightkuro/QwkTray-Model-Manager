//! Basalt: the tray's third kind of server, for models in Basalt's own `.basalt` files.
//!
//! The tray writes a config for the model and starts `basalt.exe serve` with it, with no window. That runs a Python
//! server, which runs the engine: stopping ends all of them. As with llama.cpp, unloading a model ends its server, which
//! frees all its memory, and the next start plans again with what's free then. Nothing of a conversation is written to
//! disk: Basalt's conversation store on disk is off unless it's switched on by hand in the model's options.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde_json::{Map, Value, json};

use crate::config::BasaltModel;
use crate::strata::{Server, raw};
use crate::{gguf, sys};

const NO_WINDOW: u32 = 0x0800_0000; // CREATE_NO_WINDOW

// ---- where it is ---------------------------------------------------------------------------------------------

pub fn exe(dir: &Path) -> PathBuf {
    dir.join("bin").join(if cfg!(windows) { "basalt.exe" } else { "basalt" })
}

/// The Basalt folder in a folder someone picked: that one, the one above its `bin`, or the only one inside it (what
/// unpacking a download leaves).
pub fn folder(picked: &Path) -> Option<PathBuf> {
    let has = |d: &Path| exe(d).is_file();
    if has(picked) {
        return Some(picked.to_path_buf());
    }
    if let Some(up) = picked.parent().filter(|d| has(d)) {
        return Some(up.to_path_buf());
    }
    let mut inside = std::fs::read_dir(picked).ok()?.flatten().map(|e| e.path()).filter(|p| has(p));
    let one = inside.next()?;
    inside.next().is_none().then_some(one)
}

/// What the folder seems to lack. Only a hint: Basalt may find it somewhere else.
pub fn lacks(dir: &Path) -> Option<&'static str> {
    if !dir.join(if cfg!(windows) { r".venv\Scripts\python.exe" } else { ".venv/bin/python" }).is_file() {
        return Some("It has no Python environment yet (.venv). Basalt's install guide says how to make it.");
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let cuda = std::env::var_os("CUDA_PATH").map(PathBuf::from).unwrap_or_default();
    let has = |d: &Path| {
        std::fs::read_dir(d).is_ok_and(|l| l.flatten().any(|f| {
            let n = f.file_name().to_string_lossy().to_ascii_lowercase();
            if cfg!(windows) { n.starts_with("cublas64_") && n.ends_with(".dll") } else { n.starts_with("libcublas.so") }
        }))
    };
    let places = [dir.join("bin"), cuda.join("bin"), cuda.join(r"bin\x64")].into_iter().chain(std::env::split_paths(&path));
    if places.filter(|d| d.is_absolute()).any(|d| has(&d)) {
        return None;
    }
    Some("NVIDIA's cuBLAS files (cublas64_….dll, cublasLt64_….dll) aren't in its bin folder. They're part of NVIDIA's CUDA toolkit.")
}

// ---- the model file ------------------------------------------------------------------------------------------

/// What a `.basalt` file says about its model.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub meta: gguf::Meta,
    /// only the context's part of it is filled in
    pub layout: gguf::Layout,
    /// what's loaded, in bytes, without the context and the part for pictures; and that part (0: it has none)
    pub model: u64,
    pub vision: u64,
    /// of that, what can stay in RAM
    pub experts: u64,
    /// the drafters it has, by their names in Basalt's settings
    pub drafters: Vec<&'static str>,
}

struct Section {
    name: String,
    offset: u64,
    bytes: u64,
    part: u8,
}

const HEADER: usize = 64 << 10;

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// The file's table: 64 bytes of header, then 128 for each section (name, offset, size, SHA-256, part).
fn sections(h: &[u8]) -> io::Result<Vec<Section>> {
    let num = |at: usize| h.get(at..at + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).ok_or_else(|| bad("too short"));
    if !h.starts_with(b"BASALTMF") {
        return Err(bad("not a Basalt model file"));
    }
    if num(8)? as u32 >= 3 && h.get(24).is_some_and(|p| *p > 0) {
        return Err(bad("this is a later part of a model: pick the file that ends in -01.basalt"));
    }
    let n = (num(8)? >> 32) as usize;
    if n > (HEADER - 64) / 128 {
        return Err(bad("its table of contents makes no sense"));
    }
    (0..n)
        .map(|i| {
            let at = 64 + i * 128;
            let e = h.get(at..at + 128).ok_or_else(|| bad("too short"))?;
            let name = e[..64].split(|b| *b == 0).next().unwrap_or(&[]);
            Ok(Section { name: String::from_utf8_lossy(name).into_owned(), offset: num(at + 64)?, bytes: num(at + 72)?, part: e[112] })
        })
        .collect()
}

/// The model's settings as its GGUF had them, without the word lists: those are most of the section.
#[derive(Default)]
struct Kv(Map<String, Value>);

impl<'de> Deserialize<'de> for Kv {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Kv;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("the model's settings")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Kv, A::Error> {
                let mut out = Map::new();
                while let Some(k) = m.next_key::<String>()? {
                    if k.starts_with("tokenizer.ggml.") {
                        m.next_value::<IgnoredAny>()?;
                    } else {
                        out.insert(k, m.next_value()?);
                    }
                }
                Ok(Kv(out))
            }
        }
        d.deserialize_map(V)
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Said {
    gguf_kv: Kv,
}

/// Read what the file says: its table and its `meta` section, not the weights.
pub fn read(path: &Path) -> io::Result<Facts> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Vec::with_capacity(HEADER);
    (&mut f).take(HEADER as u64).read_to_end(&mut h)?;
    let all = sections(&h)?;
    let mut text = |name: &str| -> io::Result<Option<Vec<u8>>> {
        let Some(s) = all.iter().find(|s| s.name == name) else { return Ok(None) };
        if s.bytes > 256 << 20 {
            return Err(bad("a section is too large"));
        }
        let mut b = Vec::with_capacity(s.bytes as usize);
        if s.part == 0 {
            f.seek(SeekFrom::Start(s.offset))?;
            (&mut f).take(s.bytes).read_to_end(&mut b)?;
        } else {
            // NAME-01.basalt, NAME-02.basalt, …
            let first = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let stem = first.strip_suffix("-01.basalt").ok_or_else(|| bad("its other parts can't be found"))?;
            let mut p = std::fs::File::open(path.with_file_name(format!("{stem}-{:02}.basalt", s.part as u32 + 1)))?;
            p.seek(SeekFrom::Start(s.offset))?;
            p.take(s.bytes).read_to_end(&mut b)?;
        }
        Ok(Some(b))
    };
    let said: Said = match text("meta")? {
        Some(b) => serde_json::from_slice(&b).map_err(|e| bad(&e.to_string()))?,
        None => Said::default(),
    };
    let template = text("tokenizer/chat_template.jinja")?.map(|b| String::from_utf8_lossy(&b).into_owned());
    Ok(facts_of(said, template, &all))
}

fn facts_of(said: Said, template: Option<String>, all: &[Section]) -> Facts {
    let kv = said.gguf_kv.0;
    let arch = kv.get("general.architecture").and_then(Value::as_str).unwrap_or_default().to_string();
    let number = |v: &Value| v.as_f64().or_else(|| v.as_bool().map(|b| b as u8 as f64));
    let nums = kv.iter().filter_map(|(k, v)| Some((k.clone(), number(v)?))).collect();
    let lists = kv.iter().filter_map(|(k, v)| Some((k.clone(), v.as_array()?.iter().map(|x| number(x).unwrap_or(0.0)).collect()))).collect();
    let get = |suffix: &str| kv.get(&format!("{arch}.{suffix}")).and_then(Value::as_f64);
    let sum = |f: &dyn Fn(&str) -> bool| all.iter().filter(|s| f(&s.name)).map(|s| s.bytes).sum::<u64>();
    let vision = sum(&|n| n.starts_with("vision/"));
    let experts = sum(&|n| n == "experts");
    // a model with word-group tables ("ple") has them in `gguf`: Basalt reads those from the drive as it goes
    let tables = kv.keys().any(|k| k.starts_with(&format!("{arch}.ple.")));
    let model = sum(&|n| !(n.starts_with("vision/") || n.starts_with("tokenizer/") || n == "meta" || (tables && n == "gguf")));
    let meta = gguf::Meta {
        context_length: get("context_length").map(|c| c as u64),
        chat_template: template,
        sampling: kv.iter().filter_map(|(k, v)| Some((k.strip_prefix("general.sampling.")?.to_string(), v.as_f64()?))).collect(),
        experts: get("expert_count").unwrap_or(0.0) as u32,
        layers: get("block_count").unwrap_or(0.0) as u32,
        sees: vision > 0,
        hears: false,
        arch,
    };
    let mut layout = gguf::Layout { layers: meta.layers, max_ctx: meta.context_length.unwrap_or(0), ..Default::default() };
    layout.count_context(&meta, &nums, &lists);
    let has = |p: &str| all.iter().any(|s| s.name == p || s.name.starts_with(&format!("{p}/")) || s.name.starts_with(&format!("{p}.")));
    Facts { meta, layout, model, vision, experts, drafters: ["dmtp", "dflash2", "mtp"].into_iter().filter(|d| has(d)).collect() }
}

type Known = HashMap<PathBuf, (u64, std::time::SystemTime, Option<Arc<Facts>>)>;
static KNOWN: Mutex<Option<Known>> = Mutex::new(None);

/// `read`, remembered per file. The first question starts reading on another thread and is answered with None.
pub fn facts(path: &Path) -> Option<Arc<Facts>> {
    let at = crate::files::stat(path)?;
    let mut k = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let map = k.get_or_insert_with(HashMap::new);
    if let Some((_, _, f)) = map.get(path).filter(|(l, t, _)| (*l, *t) == (at.len, at.modified)) {
        return f.clone();
    }
    map.insert(path.to_path_buf(), (at.len, at.modified, None));
    drop(k);
    let path = path.to_path_buf();
    std::thread::spawn(move || keep(&path, at.len, at.modified));
    None
}

fn keep(path: &Path, len: u64, modified: std::time::SystemTime) -> Option<Arc<Facts>> {
    let f = match read(path) {
        Ok(f) => Some(Arc::new(f)),
        Err(e) => {
            crate::log(&format!("{}: {e}", path.display()));
            None
        }
    };
    KNOWN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(path.to_path_buf(), (len, modified, f.clone()));
    f
}

/// The same for someone who can wait for it (an app's question, a start).
pub fn facts_now(path: &Path) -> Option<Arc<Facts>> {
    let at = crate::files::stat(path)?;
    facts(path).or_else(|| keep(path, at.len, at.modified))
}

// ---- running it ----------------------------------------------------------------------------------------------

/// The value of Basalt's `kv` setting that keeps the context small, for a kind of model. Each takes its own.
pub fn compact(arch: &str) -> &'static str {
    let a = arch.to_ascii_lowercase();
    if ["gemma", "ernie", "deepseek", "hy4"].iter().any(|p| a.starts_with(p)) { "fp8" } else { "int8" }
}

/// How large the context is with a `kv` setting, against 16-bit numbers. Compact is measured (3.0 GB for 256K of
/// Qwen4-35B-A3B, where 16-bit numbers alone would be 5); the rest goes by the formats' sizes.
pub fn kv_share(kv: &str) -> f64 {
    match kv {
        "compact" | "int8" | "fp8" | "k8v5" => 0.6,
        "k8v4" => 0.5,
        "nvfp4" | "q4_0" => 0.35,
        _ => 1.1,
    }
}

/// The thinking default every app gets: its level (Strata's words: off, low, high) and the most tokens (0: no limit).
#[derive(Clone, Default, Debug)]
pub struct Think {
    pub effort: Option<String>,
    pub cap: u32,
}

/// Basalt's config for one model. A name it doesn't know stops its start, so only what's set goes in.
fn config(m: &BasaltModel, f: Option<&Facts>, think: &Think) -> Value {
    let mut e = Map::new();
    e.insert("model".into(), json!(m.file));
    e.insert("alias".into(), json!(m.name));
    e.insert("gpu".into(), json!(0));
    e.insert("max-context".into(), json!(m.ctx));
    match m.kv.as_str() {
        "" => {}
        "compact" => {
            e.insert("kv".into(), json!(compact(f.map(|f| f.meta.arch.as_str()).unwrap_or(""))));
        }
        kv => {
            e.insert("kv".into(), json!(kv));
        }
    }
    if !m.drafter.is_empty() {
        e.insert("drafter".into(), json!(m.drafter));
    }
    if m.vision && f.is_none_or(|f| f.vision > 0) {
        e.insert("vision".into(), json!("dynamic"));
    }
    if f.is_some_and(|f| f.thinks()) {
        if let Some(t) = &think.effort {
            e.insert("reasoning-effort".into(), json!(if t == "off" { "none" } else { t }));
        }
        if think.cap > 0 && think.effort.as_deref() != Some("off") {
            e.insert("reasoning-budget-tokens".into(), json!(think.cap));
        }
    }
    // the user's own, last: they win, and null takes one of the above out
    for (k, v) in &m.options {
        if v.is_null() {
            e.shift_remove(k);
        } else {
            e.insert(k.clone(), v.clone());
        }
    }
    json!({ "version": 2, "models": [e], "server": { "host": "127.0.0.1", "port": m.port, "totals-file": "none" } })
}

impl Facts {
    pub fn can(&self) -> gguf::Abilities {
        gguf::abilities_in(&self.meta, None)
    }
    fn thinks(&self) -> bool {
        self.can().thinks
    }
}

/// Up and loaded; up and loading; or not there. (It answers 503 for a moment while it looks at its models.)
pub fn health(port: u16) -> Server {
    let Some((code, text)) = raw(port, "GET", "/health", None, Duration::from_millis(1500)) else { return Server::Down };
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    match code {
        200 if v["loaded"] == true => Server::Ready,
        200 | 503 if v["service"] == "basalt" => Server::Unloaded,
        _ => Server::Down,
    }
}

fn file_of(log_dir: &Path, name: &str, end: &str) -> PathBuf {
    let slug: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    log_dir.join(format!("basalt-{slug}.{end}"))
}

/// Basalt plans with the memory that's free when it starts, and what ran before gives its back a moment after it's gone.
fn settle() {
    let mut last = sys::ram().used;
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(500));
        let now = sys::ram().used;
        if last - now < 0.15 {
            return;
        }
        last = now;
    }
}

/// Start `m` and wait until it's loaded, so that a start that fails can say why.
pub fn start(dir: &Path, m: &BasaltModel, think: &Think, log_dir: &Path) -> Result<(), String> {
    use crate::win::CommandExt;
    let exe = exe(dir);
    if !exe.is_file() {
        return Err(if dir.as_os_str().is_empty() { "Choose Basalt's folder first (Settings › Models)".into() } else { format!("{} isn't there", exe.display()) });
    }
    if !m.file.is_file() {
        return Err(format!("{} isn't there", m.file.display()));
    }
    if std::net::TcpListener::bind(("127.0.0.1", m.port)).is_err() {
        return Err(format!("port {} is taken by another program", m.port));
    }
    let facts = facts_now(&m.file);
    settle();
    let cfg = file_of(log_dir, &m.name, "json");
    let text = serde_json::to_string_pretty(&config(m, facts.as_deref(), think)).map_err(|e| e.to_string())?;
    std::fs::write(&cfg, text).map_err(|e| format!("couldn't write {}: {e}", cfg.display()))?;
    let log_path = log_dir.join("basalt.log");
    let _ = std::fs::write(&log_path, format!("> basalt serve --config {}\n", cfg.display()));
    let file = std::fs::OpenOptions::new().append(true).open(&log_path).map_err(|e| e.to_string())?;
    let mut child = std::process::Command::new(&exe)
        .args(["serve", "--config"])
        .arg(&cfg)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(file.try_clone().map_err(|e| e.to_string())?)
        .stderr(file)
        .env("PYTHONUNBUFFERED", "1")
        .env("PYTHONUTF8", "1")
        .creation_flags(NO_WINDOW)
        .spawn()
        .map_err(|e| format!("couldn't run Basalt: {e}"))?;
    let pids = file_of(log_dir, &m.name, "pid");
    let _ = std::fs::write(&pids, mark(child.id()));
    let began = Instant::now();
    let mut server = false;
    while began.elapsed() < Duration::from_secs(600) {
        std::thread::sleep(Duration::from_millis(300));
        let h = health(m.port);
        if h != Server::Down && !server {
            // the Python server too: it can outlive the program that started it
            server = true;
            if let Some(p) = sys::port_owner(m.port).filter(|p| *p != child.id()) {
                let _ = std::fs::write(&pids, format!("{}\n{}", mark(child.id()), mark(p)));
            }
        }
        if h == Server::Ready {
            return Ok(());
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            let _ = std::fs::remove_file(&pids);
            let said = why(&std::fs::read_to_string(&log_path).unwrap_or_default());
            return Err(match lacks(dir) {
                Some(l) if !server => format!("{said} {l}"),
                _ => said,
            });
        }
    }
    let _ = stop(log_dir, &m.name, m.port);
    Err("it took over 10 minutes to load".into())
}

/// A process and when it started: Windows gives process ids out again.
fn mark(pid: u32) -> String {
    format!("{pid} {}", sys::started_at(pid).unwrap_or(0))
}

/// Why a start failed, from the last thing the server printed that sounds like it.
fn why(log: &str) -> String {
    let lines: Vec<&str> = log.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('>')).collect();
    let sounds = |l: &&&str| {
        let l = l.to_ascii_lowercase();
        ["error", "refused", "failed", "not found", "cannot", "can't", "no module"].iter().any(|w| l.contains(w)) && !l.contains("] warning")
    };
    let line = lines.iter().rev().find(sounds).or(lines.last()).copied().unwrap_or("basalt.exe stopped");
    line.trim_start_matches("[server]").trim().chars().take(240).collect()
}

/// End the server the tray started for `name`, and everything it started.
pub fn stop(log_dir: &Path, name: &str, port: u16) -> Result<(), String> {
    #[cfg(windows)]
    use crate::win::CommandExt;
    let pf = file_of(log_dir, name, "pid");
    let ours: Vec<u32> = ours(&std::fs::read_to_string(&pf).unwrap_or_default(), sys::started_at);
    for pid in &ours {
        // (the first takes the others along, unless it was gone already)
        if sys::started_at(*pid).is_some() {
            #[cfg(unix)]
            crate::linux::proc::end_tree(*pid);
            #[cfg(windows)]
            let _ = std::process::Command::new("taskkill").args(["/pid", &pid.to_string(), "/t", "/f"]).creation_flags(NO_WINDOW).output();
        }
    }
    // it stops answering before it has given its memory back, and the next model plans with what's free
    let until = Instant::now() + Duration::from_secs(15);
    for pid in &ours {
        sys::ended(*pid, until.saturating_duration_since(Instant::now()));
    }
    let _ = std::fs::remove_file(&pf);
    for _ in 0..40 {
        if health(port) == Server::Down {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(if ours.is_empty() { format!("Something else is serving port {port}, not a Basalt the tray started.") } else { "Basalt is still running".into() })
}

/// The processes in a pid file that are still the ones it means.
fn ours(text: &str, started: impl Fn(u32) -> Option<u64>) -> Vec<u32> {
    text.lines()
        .filter_map(|l| {
            let (pid, at) = l.split_once(' ')?;
            let (pid, at) = (pid.parse::<u32>().ok()?, at.trim().parse::<u64>().ok()?);
            (at != 0 && started(pid) == Some(at)).then_some(pid)
        })
        .collect()
}

/// When the tray started this model's server (for Uptime).
pub fn started(log_dir: &Path, name: &str) -> Option<f64> {
    let t = std::fs::metadata(file_of(log_dir, name, "pid")).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small file with the layout of a real one: a table, then the sections.
    fn file(parts: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut head = b"BASALTMF".to_vec();
        head.extend(2u32.to_le_bytes());
        head.extend((parts.len() as u32).to_le_bytes());
        head.resize(64, 0);
        let mut body: Vec<u8> = vec![];
        for (name, b) in parts {
            let mut e = name.as_bytes().to_vec();
            e.resize(64, 0);
            e.extend(((HEADER + body.len()) as u64).to_le_bytes());
            e.extend((b.len() as u64).to_le_bytes());
            e.resize(128, 0);
            head.extend(e);
            body.extend(b);
        }
        head.resize(HEADER, 0);
        head.extend(body);
        head
    }

    fn qwen() -> Facts {
        let meta = json!({ "name": "A model", "gguf_kv": {
            "general.architecture": "qwen4exp", "general.sampling.temp": 1.0, "qwen4exp.block_count": 4, "qwen4exp.context_length": 1048576,
            "qwen4exp.attention.head_count_kv": 2, "qwen4exp.attention.key_length": 256, "qwen4exp.attention.value_length": 256,
            "qwen4exp.attention.recurrent_layers": [true, true, true, false], "qwen4exp.expert_count": 256, "qwen4exp.ple.ngram_size": 3,
            "tokenizer.ggml.tokens": ["a", "b"] } });
        let path = std::env::temp_dir().join(format!("qwktray {}.basalt", std::process::id()));
        std::fs::write(&path, file(&[
            ("tokenizer/chat_template.jinja", b"{% if tools %}{% endif %}{% if enable_thinking %}<think>{% endif %}".to_vec()),
            ("dense", vec![0; 100]), ("experts", vec![0; 1000]), ("gguf", vec![0; 5000]), ("mtp/dense", vec![0; 10]), ("vision/mmproj", vec![0; 70]),
            ("dflash2", vec![0; 20]), ("meta", meta.to_string().into_bytes()),
        ])).unwrap();
        let f = read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        f
    }

    #[test]
    fn a_model_file_says_what_it_is() {
        let f = qwen();
        assert_eq!((f.meta.arch.as_str(), f.layout.max_ctx), ("qwen4exp", 1 << 20));
        assert_eq!((f.model, f.vision, f.experts), (1130, 70, 1000), "the tables in `gguf` are read from the drive");
        assert_eq!(f.drafters, ["dflash2", "mtp"]);
        assert_eq!(f.layout.kv_full_per_token, 2 * 512 * 2, "one layer of four keeps the context");
        assert_eq!(f.meta.sampling["temp"], 1.0);
        let can = f.can();
        assert!(can.tools && can.thinks && !can.sees, "pictures are off until they're switched on");
        assert!(sections(b"GGUF").is_err());
        let mut later = file(&[]);
        (later[8], later[24]) = (3, 1);
        assert!(sections(&later).err().unwrap().to_string().contains("-01.basalt"));
    }

    #[test]
    fn the_config_has_only_what_is_set() {
        let f = qwen();
        let m = BasaltModel { name: "m".into(), file: r"C:\m\a.basalt".into(), ctx: 131072, port: 8111, ..Default::default() };
        let c = config(&m, Some(&f), &Think::default());
        assert_eq!(c, json!({ "version": 2, "models": [{ "model": r"C:\m\a.basalt", "alias": "m", "gpu": 0, "max-context": 131072 }],
                              "server": { "host": "127.0.0.1", "port": 8111, "totals-file": "none" } }));
        let options = [("answer-room".to_string(), json!(0)), ("gpu".to_string(), Value::Null)].into_iter().collect();
        let m = BasaltModel { kv: "compact".into(), drafter: "dflash2".into(), vision: true, options, ..m };
        let e = config(&m, Some(&f), &Think { effort: Some("off".into()), cap: 500 })["models"][0].clone();
        assert_eq!((&e["kv"], &e["drafter"], &e["vision"], &e["answer-room"], &e["reasoning-effort"]), (&json!("int8"), &json!("dflash2"), &json!("dynamic"), &json!(0), &json!("none")));
        assert!(e.get("gpu").is_none() && e.get("reasoning-budget-tokens").is_none());
        // no thinking default for a model that doesn't think, and none that isn't known to
        assert!(config(&m, None, &Think { effort: Some("low".into()), cap: 9 })["models"][0].get("reasoning-effort").is_none());
        assert_eq!((compact("gemma4"), compact("qwen4exp")), ("fp8", "int8"));
    }

    #[test]
    fn only_the_processes_it_started_are_ended() {
        let started = |pid: u32| match pid { 10 => Some(500), 11 => Some(900), _ => None };
        assert_eq!(ours("10 500\n11 600\n12 700\n", started), [10], "11 is another program by now, 12 is gone");
        assert!(ours("10", started).is_empty() && ours("10 0", |_| Some(0)).is_empty());
    }

    #[test]
    fn a_failed_start_says_why() {
        assert_eq!(why("> basalt serve\n[server] ready x\n[server] error: unknown setting \"foo\"\n[server] stopped\n"), "error: unknown setting \"foo\"");
        assert_eq!(why("> basalt serve\nTraceback\nModuleNotFoundError: No module named 'jinja2'\n"), "ModuleNotFoundError: No module named 'jinja2'");
        assert_eq!(why("> x\n"), "basalt.exe stopped");
        // as real ones end: the page is up already, then the load is refused
        let end = |e: &str| format!("[server] ready    http://127.0.0.1:8110/v1\n[server] warning: this CPU has no AVX-512\n[server] error: {e}\n[server] engine log: C:\\x\\engine.log\n[server] stopped\n");
        for e in ["modern model: use launch.py --model to prepare the Ampere cache", "dflash2: the drafter's shapes do not fit its section"] {
            assert_eq!(why(&end(e)), format!("error: {e}"));
        }
    }

    #[test]
    fn a_picked_folder_leads_to_the_right_one() {
        let root = std::env::temp_dir().join(format!("qwktray basalt {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let one = root.join("basalt-v1");
        std::fs::create_dir_all(one.join("bin")).unwrap();
        std::fs::write(exe(&one), "").unwrap();
        for picked in [&one, &one.join("bin"), &root] {
            assert_eq!(folder(picked).as_ref(), Some(&one));
        }
        assert!(lacks(&one).is_some_and(|l| l.contains(".venv")));
        let two = exe(&root.join("basalt-v2"));
        std::fs::create_dir_all(two.parent().unwrap()).unwrap();
        std::fs::write(two, "").unwrap();
        assert_eq!(folder(&root), None, "two of them: which one?");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A real file (QWK_BASALT): what's read from it.
    #[test]
    #[ignore]
    fn live_file() {
        let Ok(p) = std::env::var("QWK_BASALT") else { return };
        let t = Instant::now();
        let f = read(Path::new(&p)).unwrap();
        println!("{}, {:?}: model {:.1} GB, experts {:.1} GB, vision {:.1} GB, drafters {:?}, context to {} at {} bytes a token, can {:?}",
                 f.meta.arch, t.elapsed(), f.model as f64 / 1e9, f.experts as f64 / 1e9, f.vision as f64 / 1e9, f.drafters, f.layout.max_ctx, f.layout.kv_full_per_token, f.can());
        assert!(f.model > 0);
    }

    /// The whole way with a real Basalt: QWK_BASALT_DIR and QWK_BASALT. It takes the graphics card for a minute.
    #[test]
    #[ignore]
    fn live_server() {
        let (Ok(dir), Ok(p)) = (std::env::var("QWK_BASALT_DIR"), std::env::var("QWK_BASALT")) else { return };
        let logs = std::env::temp_dir().join("qwktray basalt live");
        std::fs::create_dir_all(&logs).unwrap();
        let m = BasaltModel { name: "live".into(), file: p.into(), ctx: 16384, port: 8119, kv: "compact".into(), ..Default::default() };
        let t = Instant::now();
        let r = start(Path::new(&dir), &m, &Think { effort: Some("low".into()), cap: 0 }, &logs);
        println!("start: {r:?} in {:?}", t.elapsed());
        let said = r.is_ok().then(|| crate::gateway::fetch(m.port, "POST", "/v1/chat/completions",
            Some(json!({ "model": "live", "messages": [{ "role": "user", "content": "Say hello." }], "max_tokens": 200 }).to_string().as_bytes()), Duration::from_secs(120)));
        println!("answer: {:?}", said.flatten().map(|(c, b)| (c, String::from_utf8_lossy(&b).chars().take(600).collect::<String>())));
        println!("figures: {:?}", crate::strata::metrics(m.port));
        println!("processes: {:?}", std::fs::read_to_string(file_of(&logs, "live", "pid")));
        let pids = ours(&std::fs::read_to_string(file_of(&logs, "live", "pid")).unwrap_or_default(), sys::started_at);
        let t = Instant::now();
        let s = stop(&logs, "live", m.port);
        println!("stop: {s:?} in {:?}; then {:?}", t.elapsed(), health(m.port));
        assert!(pids.iter().all(|p| sys::ended(*p, Duration::ZERO)), "its memory is free when stop returns");
        assert!(r.is_ok() && s.is_ok() && health(m.port) == Server::Down);
    }
}
