//! The gateway: one 127.0.0.1 port for every local model. Apps call OpenAI-style paths and name a model; the gateway
//! makes room on the GPU (see residency.rs), loads that model, and forwards the request to its server untouched,
//! streaming the answer back.
//!
//! - text: /v1/chat/completions, /v1/completions, /v1/responses, /v1/embeddings -> Strata, llama-server or Basalt
//! - voice: /v1/audio/speech -> breeze-server or audiocpp_server (Drama 3)
//! - images: /v1/images/generations -> ComfyUI, by filling a workflow template; /comfy/... -> ComfyUI's own API
//! - GET /v1/models; POST /x/lease, /x/load, /x/unload for apps that need a model for a while
//!
//! Privacy: requests and answers pass through memory only. The log gets one line per request (path, model, status,
//! time), never a prompt or an answer. ComfyUI's image files are deleted once they're read.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::pictures;
use crate::config::{Rest, Service, Settings};
use crate::engine::{Engine, plain};
use crate::image_apps;
use crate::jobs::{self, Job};
use crate::residency::{self, Policy, Room, Unit};
use crate::services;
use crate::strata::{self, Server};
use crate::turns::{self, AppUse, Rules, Session, Ticket};

/// A text model the tray can run, as the gateway sees it (filled in by the panel on each refresh).
#[derive(Clone, Debug, PartialEq)]
pub struct TextModel {
    pub id: String,
    pub label: String,
    pub vram: f64,
    pub ram: f64,
    /// all it takes in RAM, told to apps (`ram` is what the planner sets aside for it)
    pub ram_all: f64,
    pub large: bool,
    /// strata | llama | basalt
    pub backend: String,
    /// the context it runs with (0: unknown)
    pub ctx: u32,
    /// other names apps use for it (Strata's own model name, e.g. qwen4-35b-a3b-custom)
    pub aliases: Vec<String>,
    pub cost: CtxCost,
}

/// What a model takes on the card at a context (GB), and the most it was made for. All 0: not known, or (Strata) it fits
/// itself into VRAM and RAM.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CtxCost {
    pub base: f64,
    /// per 1K tokens: of the layers that keep the whole context, and of the sliding-window ones (up to their window)
    pub full: f64,
    pub swa: f64,
    pub window: u32,
    pub max: u32,
}

impl CtxCost {
    fn vram_at(&self, ctx: u32) -> Option<f64> {
        (self.base > 0.0).then(|| self.base + (self.full * ctx as f64 + self.swa * ctx.min(self.window) as f64) / 1024.0)
    }

    /// The largest whole-K context that stays within `room`.
    fn fits(&self, room: f64) -> Option<u32> {
        let top = if self.max > 0 { self.max } else { 1 << 20 } / 1024;
        self.vram_at(0)?;
        let (mut lo, mut hi) = (0, top);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if self.vram_at(mid * 1024)? <= room { lo = mid } else { hi = mid - 1 }
        }
        Some(lo * 1024)
    }
}

/// The panel's side of the text model: which one is current and how it's doing.
#[derive(Clone, Debug, Default)]
pub struct TextState {
    pub current: String,
    pub port: u16,
    /// who runs it
    pub engine: Engine,
    pub health: Option<Server>,
    /// the panel is starting / stopping / switching something
    pub busy: bool,
    /// why its last start failed ("": it didn't)
    pub failed: String,
    /// when its own server last answered something, from the regular check (apps may ask it directly)
    pub used: Option<Instant>,
    /// the context it runs (or is being started) with, which an app may have asked for (0: off, or not known)
    pub ctx: u32,
    /// Strata was started to unload it when idle
    pub naps: bool,
    pub models: Vec<TextModel>,
}

impl TextState {
    /// Why its last start failed, to put after a sentence.
    fn why(&self) -> String {
        if self.failed.is_empty() { String::new() } else { format!(": {}", self.failed) }
    }
}

/// A message for apps, which may be on other devices: files by their names, without the folders they're in.
#[cfg(unix)]
pub use crate::linux::without_folders;

/// A message for apps, which may be on other devices: files by their names, without the folders they're in.
#[cfg(windows)]
pub fn without_folders(text: &str) -> String {
    let b = text.as_bytes();
    // a drive's letter and what follows it. Its bytes are never part of a longer character, so cutting there is fine
    let drive = |i: usize| b[i].is_ascii_alphabetic() && b.get(i + 1..i + 3) == Some(b":\\".as_slice());
    let (mut out, mut done, mut i) = (String::new(), 0, 0);
    while i < b.len() {
        if !drive(i) {
            i += 1;
            continue;
        }
        // on to the last \ before something no path has, or the next path
        let end = (i + 2..b.len()).find(|&j| b":\n\"'<>|".contains(&b[j]) || drive(j)).unwrap_or(b.len());
        let last = text[..end].rfind('\\').unwrap_or(i + 2);
        out += &text[done..i];
        (done, i) = (last + 1, end.max(last + 1));
    }
    out + &text[done..]
}

/// A server that was started, and is down for this long, has ended.
const ENDED: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// Why the default text model isn't brought back yet.
#[derive(Default)]
struct Away {
    /// the user unloaded or stopped it (or it couldn't load): it waits until a text model is asked for again
    parked: bool,
    /// an app freed it then
    freed: Option<Instant>,
    /// it's coming back now
    coming: bool,
    /// asked the panel for a step towards standby or offline
    resting: bool,
}

/// What the gateway asks the panel to do with the text model.
#[derive(Clone, Debug)]
pub enum TextCmd {
    Start,
    Switch(String),
    Unload,
    /// one step towards how the default model waits: stop what runs, pick it, start its server without the model
    Rest(String),
    /// run this model with this context, for that app: until it's unloaded, and without changing the user's setting
    Context(String, u32, String),
}

/// Two context sizes that are the same for our purposes: servers round them up a little.
fn near(a: u32, b: u32) -> bool {
    a.abs_diff(b) < 1024
}

#[derive(Default)]
struct Rt {
    inflight: usize,
    last_used: Option<Instant>,
    /// not used yet: when the regular check first saw it
    seen: Option<Instant>,
    /// the same, by anyone but the other PC (partner.rs)
    mine: Option<Instant>,
    /// being unloaded: new requests wait
    evicting: bool,
    /// ComfyUI ran something since the last /free
    loaded_flag: bool,
    /// requests served through the gateway since the tray started, and how long the last one took
    requests: u64,
    last_ms: Option<u64>,
    /// each app's use of it
    by: HashMap<String, AppUse>,
    /// an image server: what the workflow it ran last takes, when that workflow says
    est: Option<Est>,
}

/// What a workflow takes, from its own file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Est {
    pub vram: f64,
    pub ram: f64,
    pub large: bool,
}

/// Who asks for a model, and how.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    /// the app's name ("" for the user, in the tray)
    pub app: String,
    /// an app's request: takes turns, and leaves "manual" models alone. The user's click doesn't.
    pub by_request: bool,
    /// have the weights in memory before returning (Strata otherwise loads with the first message)
    pub full: bool,
    /// don't wait for a turn: fail and say who's using it
    pub no_wait: bool,
    pub est: Option<Est>,
    /// a text model with this context (None: as it is)
    pub ctx: Option<u32>,
    /// `ctx` is the least it needs, not exactly what it wants (Ollama's num_ctx)
    pub at_least: bool,
}

impl Ask {
    fn from(app: &str) -> Ask {
        Ask { app: app.into(), by_request: true, ..Default::default() }
    }
    fn user() -> Ask {
        Ask { full: true, ..Default::default() }
    }
}

/// A request waiting for its turn, for the panel.
#[derive(Clone, Debug, PartialEq)]
pub struct Waiting {
    pub n: u64,
    pub app: String,
    pub model: String,
    pub waits_for: Vec<String>,
    pub secs: u64,
}

/// What the gateway itself knows about a model's use, for the panel (counted as requests pass: no asking the model).
#[derive(Clone, Debug, Default)]
pub struct Use {
    pub requests: u64,
    pub inflight: usize,
    pub last_used: Option<Instant>,
    pub last_ms: Option<u64>,
    /// answering something (its server's own busy flag, from the regular check)
    pub busy: bool,
}

// inside this module: it uses the hub the way the routes here do
#[path = "ollama.rs"]
mod ollama;
#[path = "partner.rs"]
pub mod partner;

pub struct Hub {
    settings: Mutex<Settings>,
    log_dir: PathBuf,
    text: Mutex<TextState>,
    rt: Mutex<HashMap<String, Rt>>,
    /// one load/unload decision at a time
    gpu: Mutex<()>,
    /// the same for models on the CPU: they never wait for the GPU's
    cpu: Mutex<()>,
    /// Ollama's usual port, when the gateway answers there too
    ollama: Mutex<ollama::Door>,
    /// who speaks (or listens) next, by model: their servers take one request at a time and refuse a second
    lines: Mutex<Vec<(String, u64)>>,
    /// id -> (model, until, app)
    leases: Mutex<HashMap<String, (String, Instant, String)>>,
    /// the model being loaded now ("" when none)
    loading: Mutex<String>,
    loading_cpu: Mutex<String>,
    away: Mutex<Away>,
    /// apps that aren't closed before then, though nothing asks anything of them (someone has their page open)
    keep_open: Mutex<HashMap<String, Instant>>,
    queue: Mutex<Vec<Ticket>>,
    tickets: AtomicU64,
    sessions: Mutex<HashMap<String, Session>>,
    jobs: Mutex<Vec<Arc<Job>>>,
    /// image apps' own models, asked for once in a while
    app_models: Mutex<HashMap<String, (Instant, Vec<String>)>>,
    /// (VRAM used, VRAM total, moved to shared memory), in GB, from the panel's reading
    gpu_now: Mutex<Option<(f64, f64, f64)>>,
    vram_total: f64,
    stop: AtomicBool,
    port: Mutex<u16>,
    text_cmd: Box<dyn Fn(TextCmd) + Send + Sync>,
    /// which voice / image servers have their model loaded, refreshed every few seconds for the panel
    snap: Mutex<Vec<(String, bool)>>,
    /// services answering something right now, from the same check
    busy_snap: Mutex<Vec<String>>,
    /// each service's last state from that check, and when: lists reuse it (a server that isn't running takes Windows
    /// about a second to refuse, so asking every one live made each GET /v1/models take over a second)
    state_snap: Mutex<HashMap<String, (services::State, Instant)>>,
    /// the other PC (multi-device sharing)
    pub two: partner::Two,
    /// GGUF headers already read (path -> (modified time, metadata))
    gguf: Mutex<HashMap<PathBuf, (std::time::SystemTime, crate::gguf::Meta)>>,
}

static HUB: OnceLock<Arc<Hub>> = OnceLock::new();

pub fn hub() -> Option<&'static Arc<Hub>> {
    HUB.get()
}

const LEASE_SECS: u64 = 120;
/// An image app isn't closed for this long after someone's page of it was last used (`/x/apps/<id>/open`).
const STAYS: Duration = Duration::from_secs(15 * 60);

/// Start the gateway, listening on `settings.gateway_port` (0: no listener, the planner still runs).
/// After `stop_all` it can start again: the same hub, new threads.
pub fn start(settings: Settings, log_dir: PathBuf, text_cmd: impl Fn(TextCmd) + Send + Sync + 'static) -> &'static Arc<Hub> {
    let vram_total = crate::sys::gpu_info().map(|g| g.1).unwrap_or(12.0);
    let port = settings.gateway_port;
    let mut fresh = false;
    let hub = HUB.get_or_init(|| {
        fresh = true;
        Arc::new(Hub {
            settings: Mutex::new(settings.clone()),
            log_dir,
            text: Mutex::new(TextState::default()),
            rt: Mutex::new(HashMap::new()),
            gpu: Mutex::new(()),
            cpu: Mutex::new(()),
            ollama: Mutex::new(Default::default()),
            lines: Mutex::new(vec![]),
            leases: Mutex::new(HashMap::new()),
            loading: Mutex::new(String::new()),
            loading_cpu: Mutex::new(String::new()),
            away: Mutex::new(Away::default()),
            keep_open: Mutex::new(HashMap::new()),
            queue: Mutex::new(vec![]),
            tickets: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
            jobs: Mutex::new(vec![]),
            app_models: Mutex::new(HashMap::new()),
            gpu_now: Mutex::new(None),
            vram_total,
            stop: AtomicBool::new(false),
            port: Mutex::new(0),
            text_cmd: Box::new(text_cmd),
            snap: Mutex::new(vec![]),
            busy_snap: Mutex::new(vec![]),
            state_snap: Mutex::new(HashMap::new()),
            two: Default::default(),
            gguf: Mutex::new(HashMap::new()),
        })
    });
    if !fresh {
        if !hub.stop.load(Ordering::Relaxed) {
            return hub; // already running
        }
        hub.stop.store(false, Ordering::Relaxed);
        hub.set_settings(&settings);
    }
    if port != 0 {
        listen(hub.clone(), port);
    }
    let h = hub.clone();
    std::thread::spawn(move || tick_loop(h));
    let h = hub.clone();
    std::thread::spawn(move || partner::run(h));
    let h = hub.clone();
    std::thread::spawn(move || {
        while !h.stop.load(Ordering::Relaxed) {
            let mut busy = vec![];
            let loaded: Vec<(String, bool)> = {
                let services = h.services();
                services
                    .iter()
                    .map(|s| {
                        let st = services::state(s);
                        lock(&h.state_snap).insert(s.id.clone(), (st, Instant::now()));
                        if st.busy {
                            busy.push(s.id.clone());
                            // used from its own window, perhaps: that counts as use too
                            let mut rt = lock(&h.rt);
                            let r = rt.entry(s.id.clone()).or_default();
                            r.last_used = Some(Instant::now());
                            if !r.by.iter().any(|(a, u)| u.inflight > 0 && partner::is_guest(a)) {
                                r.mine = r.last_used;
                            }
                        } else if st.loaded {
                            lock(&h.rt).entry(s.id.clone()).or_default().last_used.get_or_insert_with(Instant::now);
                        }
                        let flag = lock(&h.rt).get(&s.id).map(|r| r.loaded_flag).unwrap_or(false);
                        (s.id.clone(), st.up && (st.loaded || (s.untold() && flag)))
                    })
                    .collect()
            };
            for s in h.services().iter().filter(|s| matches!(s.backend.as_str(), image_apps::SWARM | image_apps::OPENAI)) {
                let up = lock(&h.state_snap).get(&s.id).is_some_and(|(st, _)| st.up);
                let old = lock(&h.app_models).get(&s.id).is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(60));
                if up && old {
                    if let Ok(m) = image_apps::models(&s.backend, s.port) {
                        lock(&h.app_models).insert(s.id.clone(), (Instant::now(), m));
                    }
                }
            }
            *lock(&h.snap) = loaded;
            *lock(&h.busy_snap) = busy;
            std::thread::sleep(Duration::from_secs(3));
        }
        lock(&h.snap).clear();
    });
    hub
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn listen(hub: Arc<Hub>, port: u16) {
    // "localhost" is ::1 first for some apps. Nobody else can reach it either.
    if let Ok(six) = TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, port)) {
        let hub = hub.clone();
        std::thread::spawn(move || {
            for conn in six.incoming() {
                if hub.stop.load(Ordering::Relaxed) {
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
    match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))) {
        Ok(listener) => {
            *lock(&hub.port) = port;
            crate::log(&format!("gateway on http://127.0.0.1:{port}"));
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    if hub.stop.load(Ordering::Relaxed) {
                        *lock(&hub.port) = 0;
                        crate::log("gateway stopped");
                        break;
                    }
                    if let Ok(c) = conn {
                        crate::sys::keep_private(&c); // or a server started for this request keeps it open
                        let h = hub.clone();
                        std::thread::spawn(move || handle(&h, c));
                    }
                }
            });
        }
        Err(e) => crate::log(&format!("gateway: port {port} unavailable ({e})")),
    }
}

impl Hub {
    pub fn port(&self) -> u16 {
        *lock(&self.port)
    }

    /// Does it take requests (not in "Keep offline")?
    pub fn is_open(&self) -> bool {
        !self.stop.load(Ordering::Relaxed) && self.port() != 0
    }

    /// (service id, model loaded) from the last check, a few seconds old at most
    pub fn loaded_services(&self) -> Vec<(String, bool)> {
        lock(&self.snap).clone()
    }

    /// How a model has been used through the gateway (nothing is asked of the model itself).
    pub fn usage(&self, id: &str) -> Use {
        let busy = lock(&self.busy_snap).iter().any(|b| b == id);
        let rt = lock(&self.rt);
        let r = rt.get(id);
        Use {
            requests: r.map(|r| r.requests).unwrap_or(0),
            inflight: r.map(|r| r.inflight).unwrap_or(0),
            last_used: r.and_then(|r| r.last_used),
            last_ms: r.and_then(|r| r.last_ms),
            busy,
        }
    }

    /// Load (in the background) as if a request asked; Err when it can't.
    pub fn load_in_background(self: &Arc<Self>, id: &str, done: impl FnOnce(Result<(), String>) + Send + 'static) {
        let (h, id) = (self.clone(), id.to_string());
        std::thread::spawn(move || done(h.acquire(&id, &Ask::user(), &|| true).map(drop)));
    }

    pub fn unload_in_background(self: &Arc<Self>, id: &str, done: impl FnOnce(Result<(), String>) + Send + 'static) {
        let (h, id) = (self.clone(), id.to_string());
        std::thread::spawn(move || done(h.unload(&id)));
    }

    pub fn loading(&self, id: &str) -> bool {
        *lock(&self.loading) == id || *lock(&self.loading_cpu) == id
    }

    /// A voice or image model is loaded, loading or working: the VRAM it takes is ours, not another app's.
    pub fn services_in_use(&self) -> bool {
        let ids: Vec<String> = self.services().into_iter().filter(|s| !s.on_cpu()).map(|s| s.id).collect();
        let loading = lock(&self.loading).clone();
        if ids.contains(&loading) || lock(&self.snap).iter().any(|(id, on)| *on && ids.contains(id)) {
            return true;
        }
        let rt = lock(&self.rt);
        ids.iter().any(|id| rt.get(id).is_some_and(|r| r.inflight > 0 || r.last_used.is_some_and(|t| t.elapsed() < Duration::from_secs(30))))
    }

    pub fn set_settings(&self, s: &Settings) {
        *lock(&self.settings) = s.clone();
    }

    pub fn set_gpu(&self, now: Option<(f64, f64, f64)>) {
        *lock(&self.gpu_now) = now;
    }

    pub fn set_text(&self, t: TextState) {
        let mut now = lock(&self.text);
        // started or switched to here, by the user or an app: that's use, too
        let came = t.health == Some(Server::Ready) && (now.health != t.health || now.current != t.current) && self.two.loading.load(Ordering::Relaxed) == 0;
        let picked = !now.current.is_empty() && now.current != t.current && self.two.loading.load(Ordering::Relaxed) == 0;
        let id = t.current.clone();
        let direct = t.used;
        *now = t;
        drop(now);
        if came || picked {
            lock(&self.rt).entry(id).or_default().mine = Some(Instant::now());
        } else if direct.is_some() {
            let mut rt = lock(&self.rt);
            let r = rt.entry(id).or_default();
            r.mine = r.mine.max(direct);
        }
    }

    fn services(&self) -> Vec<Service> {
        let st = lock(&self.settings);
        if !st.ext("services") {
            return vec![];
        }
        st.services.iter().filter(|s| s.available()).cloned().collect()
    }

    fn service(&self, id: &str) -> Option<Service> {
        self.services().into_iter().find(|s| s.id == id)
    }

    /// Every model with its estimate and whether it's loaded now (asks each running server).
    /// A service's state from the regular check when it's recent, else asked now.
    fn state_recent(&self, s: &Service) -> services::State {
        // (copied out first: asking a server that's down takes a while, and nobody should wait for that)
        let known = lock(&self.state_snap).get(&s.id).copied();
        match known {
            Some((st, at)) if at.elapsed() < Duration::from_secs(8) => st,
            _ => services::state(s),
        }
    }

    /// What's loaded and what it takes, asking each server now (for decisions: loading, evicting).
    pub fn units(&self) -> Vec<Unit> {
        self.units_from(false)
    }

    fn units_from(&self, recent: bool) -> Vec<Unit> {
        let services = self.services();
        let states: Vec<(String, services::State)> =
            services.iter().map(|s| (s.id.clone(), if recent { self.state_recent(s) } else { services::state(s) })).collect();
        let text = lock(&self.text).clone();
        let settings = lock(&self.settings).clone();
        let rt = lock(&self.rt);
        let used = |id: &str| rt.get(id).and_then(|r| r.last_used).unwrap_or_else(|| Instant::now() - Duration::from_secs(86_400));
        let mut out = vec![];
        for t in &text.models {
            out.push(Unit {
                id: t.id.clone(),
                vram: t.vram,
                ram: t.ram,
                large: t.large,
                // (the default one makes room like any other: `bring_back` loads it again)
                policy: match Policy::parse(settings.policy.get(&t.id).map(String::as_str)) { Policy::Keep => Policy::Auto, p => p },
                loaded: t.id == text.current && text.health == Some(Server::Ready),
                last_used: used(&t.id),
                cpu: false,
            });
        }
        for s in &services {
            let st = states.iter().find(|x| x.0 == s.id).map(|x| x.1).unwrap_or_default();
            let flag = rt.get(&s.id).map(|r| r.loaded_flag).unwrap_or(false);
            // once it runs, what it really takes (ComfyUI's grows with each model it loads, so it keeps its estimate)
            let measured = (s.kind != "image").then(|| services::pid(s, &self.log_dir)).flatten().and_then(crate::sys::vram_of).filter(|v| *v > 0.3);
            let est = rt.get(&s.id).filter(|r| r.loaded_flag).and_then(|r| r.est);
            out.push(Unit {
                id: s.id.clone(),
                vram: measured.map(|v| v + 0.2).or(est.map(|e| e.vram)).unwrap_or(s.vram_gb as f64),
                ram: est.map(|e| e.ram).unwrap_or(s.ram_gb as f64),
                large: est.map(|e| e.large).unwrap_or(s.large),
                policy: Policy::parse(settings.policy.get(&s.id).map(String::as_str)),
                loaded: st.up && (st.loaded || (s.untold() && flag)),
                last_used: used(&s.id),
                cpu: s.on_cpu(),
            });
        }
        out
    }

    fn room(&self) -> Room {
        let r = crate::sys::ram();
        Room { vram: (self.vram_total - 1.0).max(1.0), ram_free: (r.total - r.used - 4.0).max(0.0) }
    }

    /// Make room for `id`, load it, and count one request on it until the guard drops.
    pub fn acquire(self: &Arc<Self>, id: &str, ask: &Ask, alive: &dyn Fn() -> bool) -> Result<Guard, String> {
        if self.sends_all(ask) {
            return Err(format!("this PC is set to Client Only (Settings › Multi-device), so {id} doesn't run here"));
        }
        if let Some(g) = self.join(id, ask) {
            return Ok(g);
        }
        // on the CPU it's in nobody's way: no turn to wait for, nothing to unload
        if self.service(id).is_some_and(|s| s.on_cpu()) {
            if ask.by_request && Policy::parse(lock(&self.settings).policy.get(id).map(String::as_str)) == Policy::Manual {
                return Err(format!("{id} is set to load only from the tray"));
            }
            let _cpu = lock(&self.cpu);
            if let Some(g) = self.join(id, ask) {
                return Ok(g);
            }
            *lock(&self.loading_cpu) = id.to_string();
            let r = self.load_now(id, ask.full);
            lock(&self.loading_cpu).clear();
            r?;
            return Ok(self.count(id, ask));
        }
        // an app takes its turn (without holding the GPU decision: others may go meanwhile); the user goes right in
        let _ticket = if ask.by_request { Some(self.take_turn(id, ask, alive)?) } else { None };
        let _gpu = lock(&self.gpu);
        // loaded by whoever had the GPU before us (requests that waited for the same model go in together)
        if let Some(g) = self.join(id, ask) {
            return Ok(g);
        }
        let ctx = self.ctx_wanted(id, ask);
        for v in &self.plan(self.units(), id, ask)? {
            if v == id {
                continue; // it only starts again, below
            }
            crate::log(&format!("gateway: unloading {v} to make room for {id}"));
            self.unload_now(v)?;
        }
        *lock(&self.loading) = id.to_string();
        let r = match ctx {
            Some(c) => self.start_with(id, c, &ask.app).and_then(|_| self.load_now(id, ask.full)),
            None => self.load_now(id, ask.full),
        };
        lock(&self.loading).clear();
        r?;
        let mut rt = lock(&self.rt);
        let r = rt.entry(id.to_string()).or_default();
        if self.service(id).map(|s| s.untold()).unwrap_or(false) {
            r.loaded_flag = true;
            r.est = ask.est;
        }
        drop(rt);
        Ok(self.count(id, ask))
    }

    /// The context a text model runs with now, or would when it's loaded.
    fn ctx_now(&self, id: &str) -> u32 {
        let t = lock(&self.text);
        if t.current == id && t.ctx > 0 && !matches!(t.health, None | Some(Server::Down)) {
            return t.ctx;
        }
        t.models.iter().find(|m| m.id == id).map_or(0, |m| m.ctx)
    }

    /// The context `id` has to be started again with for this request; None when it's fine as it is.
    fn ctx_wanted(&self, id: &str, ask: &Ask) -> Option<u32> {
        let want = ask.ctx.filter(|_| self.is_text(id))?;
        let now = self.ctx_now(id);
        (!near(now, want) && !(ask.at_least && now > want)).then_some(want)
    }

    /// May an app have this context? Err: the HTTP status, why not, and the largest that fits (if that's the reason).
    fn ctx_allowed(&self, id: &str, want: u32) -> Result<(), (u16, String, Option<u32>)> {
        if !lock(&self.settings).apps_ctx {
            return Err((403, "the user turned off changing a model's context from apps".into(), None));
        }
        let Some(m) = lock(&self.text).models.iter().find(|m| m.id == id).cloned() else {
            return Err((400, format!("{id} isn't a chat model: it has no context to set"), None));
        };
        if want < 1024 {
            return Err((400, "ctx is in tokens: 1024 at least".into(), None));
        }
        if m.cost.max > 0 && want > m.cost.max {
            return Err((400, format!("{id} was made for {} tokens at most", m.cost.max), None));
        }
        // the user's own size is always fine, whatever it takes
        let room = self.room().vram;
        if let (Some(v), true) = (m.cost.vram_at(want), want > m.ctx) {
            if v > room {
                let fits = m.cost.fits(room).unwrap_or(0).max(m.ctx);
                return Err((409, format!("{want} tokens would take about {v:.1} GB of VRAM, and the card has {room:.1} GB for models: {fits} fits"), Some(fits)));
            }
        }
        Ok(())
    }

    /// What Ollama's num_ctx asks for, as far as it can be had. It never makes a context smaller.
    fn ctx_at_least(&self, id: &str, n: Option<u64>) -> Option<u32> {
        let want = n.filter(|n| *n >= 1024)?.min(u32::MAX as u64) as u32;
        let max = lock(&self.text).models.iter().find(|m| m.id == id)?.cost.max;
        let want = if max > 0 { want.min(max) } else { want };
        match self.ctx_allowed(id, want) {
            Ok(()) => Some(want),
            Err((_, _, fits)) => fits,
        }
    }

    /// Which loaded models must go before `id` loads. A workflow that needs more than the one loaded now counts as
    /// not loaded yet.
    fn plan(&self, mut units: Vec<Unit>, id: &str, ask: &Ask) -> Result<Vec<String>, String> {
        if let (Some(e), Some(u)) = (ask.est, units.iter_mut().find(|u| u.id == id)) {
            if !(u.loaded && u.vram + 0.1 >= e.vram && (u.large || !e.large)) {
                (u.vram, u.ram, u.large, u.loaded) = (e.vram, e.ram, e.large, false);
            }
        }
        // another context: it's loaded again, so it's in its own way (and whoever uses it now finishes first)
        let again = self.ctx_wanted(id, ask);
        let mut itself = false;
        if let (Some(c), Some(u)) = (again, units.iter_mut().find(|u| u.id == id)) {
            itself = std::mem::replace(&mut u.loaded, false);
            if let Some(v) = lock(&self.text).models.iter().find(|m| m.id == id).and_then(|m| m.cost.vram_at(c)) {
                u.vram = v;
            }
        }
        let mut out = residency::plan(&units, id, self.room(), ask.by_request)?;
        if itself {
            out.push(id.to_string());
        }
        Ok(out)
    }

    /// Count a request in.
    fn count(self: &Arc<Self>, id: &str, ask: &Ask) -> Guard {
        if self.is_text(id) && !partner::is_guest(&ask.app) {
            self.park(false);
        }
        let mut rt = lock(&self.rt);
        let r = rt.entry(id.to_string()).or_default();
        r.inflight += 1;
        r.last_used = Some(Instant::now());
        if !partner::is_guest(&ask.app) {
            r.mine = r.last_used;
        }
        if !ask.app.is_empty() {
            let u = r.by.entry(ask.app.clone()).or_default();
            u.inflight += 1;
            u.last = Some(Instant::now());
        }
        Guard { hub: self.clone(), id: id.to_string(), app: ask.app.clone(), t0: Instant::now(), timed: true }
    }

    /// Already loaded and not on its way out: count the request in, no need for the GPU lock.
    fn join(self: &Arc<Self>, id: &str, ask: &Ask) -> Option<Guard> {
        if ask.full && self.is_text(id) && !lock(&self.text).engine.ends() && lock(&self.text).health != Some(Server::Ready) {
            return None;
        }
        if !self.units_loaded_quick(id) || self.ctx_wanted(id, ask).is_some() {
            return None;
        }
        {
            let rt = lock(&self.rt);
            if let Some(r) = rt.get(id) {
                if r.evicting {
                    return None;
                }
                // a heavier workflow than the one loaded: it has to make room first
                if let (Some(want), Some(s)) = (ask.est, self.service(id)) {
                    let now = r.est.unwrap_or(Est { vram: s.vram_gb as f64, ram: s.ram_gb as f64, large: s.large });
                    if want.vram > now.vram + 0.1 || (want.large && !now.large) {
                        return None;
                    }
                }
            }
        }
        Some(self.count(id, ask))
    }

    fn rules(&self) -> Rules {
        let s = lock(&self.settings);
        Rules { hold: Duration::from_secs(s.hold_secs as u64), one_app: s.one_app }
    }

    /// The apps in the way of loading `id` for this one, after waiting that long.
    fn blockers(&self, victims: &[String], app: &str, waited: Duration) -> Vec<String> {
        let cpu: Vec<String> = self.services().into_iter().filter(|s| s.on_cpu()).map(|s| s.id).collect();
        let uses: HashMap<String, HashMap<String, AppUse>> = lock(&self.rt).iter().filter(|(k, _)| !cpu.contains(k))
            // (nobody here waits for the other PC longer than the answer it's getting)
            .map(|(k, r)| (k.clone(), r.by.iter().filter(|(a, u)| u.inflight > 0 || !partner::is_guest(a)).map(|(a, u)| (a.clone(), u.clone())).collect())).collect();
        let sessions: Vec<Session> = lock(&self.sessions).values().cloned().collect();
        turns::waits_for(app, victims, &uses, &sessions, self.rules(), waited, &|pid| crate::sys::proc_info(pid).is_some())
    }

    /// Wait until this app may push out what's in the way (turns.rs has the rules).
    fn take_turn<'a>(&'a self, id: &str, ask: &Ask, alive: &dyn Fn() -> bool) -> Result<Turn<'a>, String> {
        let n = self.tickets.fetch_add(1, Ordering::Relaxed);
        let t0 = Instant::now();
        lock(&self.queue).push(Ticket { n, app: ask.app.clone(), model: id.into(), since: t0, ready: false, waits_for: vec![], pushed: false });
        let turn = Turn { hub: self, n };
        let mut told = false;
        loop {
            let victims = self.plan(self.units_from(true), id, ask)?;
            let waits_for = self.blockers(&victims, &ask.app, t0.elapsed());
            let go = {
                let mut q = lock(&self.queue);
                if let Some(t) = q.iter_mut().find(|t| t.n == n) {
                    t.ready = waits_for.is_empty();
                    t.waits_for = waits_for.clone();
                }
                turns::may_go(&q, n)
            };
            if go {
                if told {
                    crate::log(&format!("gateway: {id} for {} waited {} s: its turn now", ask.app, t0.elapsed().as_secs()));
                }
                return Ok(turn);
            }
            if ask.no_wait {
                return Err(if waits_for.is_empty() { "another app is ahead in line".into() } else { format!("{} is using the GPU", self.shown(waits_for).join(", ")) });
            }
            if !alive() {
                return Err("the app stopped waiting".into());
            }
            if !told && !waits_for.is_empty() {
                crate::log(&format!("gateway: {id} for {} waits for {}", ask.app, waits_for.join(", ")));
                told = true;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// Requests waiting for their turn because another app is using the GPU, the longest first.
    pub fn waiting(&self) -> Vec<Waiting> {
        lock(&self.queue)
            .iter()
            .filter(|t| !t.waits_for.is_empty() && !t.pushed)
            .map(|t| Waiting { n: t.n, app: t.app.clone(), model: t.model.clone(), waits_for: t.waits_for.clone(), secs: t.since.elapsed().as_secs() })
            .collect()
    }

    /// The user lets a waiting request in now.
    pub fn let_in(&self, n: u64) {
        if let Some(t) = lock(&self.queue).iter_mut().find(|t| t.n == n) {
            crate::log(&format!("gateway: {} let in by the user", t.app));
            t.pushed = true;
        }
    }

    /// May apps see who else uses the models?
    fn open(&self) -> bool {
        lock(&self.settings).share_usage
    }

    /// The apps' names as another app may see them.
    fn shown(&self, names: Vec<String>) -> Vec<String> {
        if self.open() || names.is_empty() { names } else { vec!["another app".into()] }
    }

    /// The app that used a model last, and how long ago; nothing when apps may not see that.
    fn last_app(&self, id: &str) -> Option<(String, u64)> {
        if !self.open() {
            return None;
        }
        let rt = lock(&self.rt);
        let (app, u) = rt.get(id)?.by.iter().max_by_key(|(_, u)| if u.inflight > 0 { Some(Instant::now()) } else { u.last })?;
        Some((app.clone(), if u.inflight > 0 { 0 } else { u.last?.elapsed().as_secs() }))
    }

    /// What loading `id` would do for this app, without doing it.
    fn preview(&self, id: &str, ask: &Ask) -> Value {
        let units = self.units_from(true);
        let loaded = units.iter().any(|u| u.id == id && u.loaded);
        let victims = match self.plan(units, id, ask) {
            Ok(v) => v,
            Err(e) => return json!({ "model": id, "loaded": loaded, "can_load": false, "reason": e, "would_unload": [], "waits_for": [] }),
        };
        let waits_for = self.shown(self.blockers(&victims, &ask.app, Duration::ZERO));
        let at = ask.ctx.and_then(|c| lock(&self.text).models.iter().find(|m| m.id == id).and_then(|m| m.cost.vram_at(c)));
        let needs = self.units_from(true).into_iter().find(|u| u.id == id).map(|u| ask.est.map(|e| (e.vram, e.ram)).unwrap_or((at.unwrap_or(u.vram), u.ram)));
        let out: Vec<Value> = victims
            .iter()
            .map(|v| {
                let last = self.last_app(v);
                json!({ "id": v, "name": lock(&self.settings).model_label(v), "last_app": last.as_ref().map(|l| l.0.clone()),
                        "last_used_s": last.map(|l| l.1), "busy": self.busy(v) })
            })
            .collect();
        json!({ "model": id, "loaded": loaded && out.is_empty(), "can_load": true, "would_unload": out, "waits_for": waits_for,
                "needs_vram_gb": needs.map(|n| round1(n.0)), "needs_ram_gb": needs.map(|n| round1(n.1)),
                "waits_at_most_s": if waits_for.is_empty() { json!(0) } else if self.rules().one_app { Value::Null } else { json!(self.rules().turn().as_secs()) } })
    }

    /// Cheap "is it loaded" without asking every server: the text model from the panel's last reading,
    /// a service from its own health.
    fn units_loaded_quick(&self, id: &str) -> bool {
        let text = lock(&self.text);
        if text.models.iter().any(|m| m.id == id) {
            return text.current == id && text.health == Some(Server::Ready);
        }
        drop(text);
        match self.service(id) {
            Some(s) => {
                let st = services::state(&s);
                st.up && (st.loaded || (s.untold() && lock(&self.rt).get(id).map(|r| r.loaded_flag).unwrap_or(false)))
            }
            None => false,
        }
    }

    fn is_text(&self, id: &str) -> bool {
        lock(&self.text).models.iter().any(|m| m.id == id)
    }

    /// Wait until it's this request's turn at a server that takes one at a time; None when the app stopped waiting.
    fn line<'a>(&'a self, id: &str, alive: &dyn Fn() -> bool) -> Option<Line<'a>> {
        let n = self.tickets.fetch_add(1, Ordering::Relaxed);
        lock(&self.lines).push((id.to_string(), n));
        let line = Line { hub: self, n };
        loop {
            let first = lock(&self.lines).iter().find(|(l, _)| l == id).map(|(_, n)| *n);
            if first == Some(n) {
                return Some(line);
            }
            if !alive() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    /// Keep the GPU, and these text models, away from every app until the result is dropped (the speed test). Err when
    /// something is using a model now; voice and image models are unloaded.
    pub fn reserve(&self, ids: Vec<String>) -> Result<Reserve<'_>, String> {
        let Ok(gpu) = self.gpu.try_lock() else { return Err("A model is loading: try again in a moment".into()) };
        let services: Vec<Service> = self.services().into_iter().filter(|s| !s.on_cpu()).collect();
        let working = {
            let rt = lock(&self.rt);
            rt.iter().any(|(id, r)| r.inflight > 0 && (self.is_text(id) || services.iter().any(|s| &s.id == id)))
        };
        if working || !lock(&self.sessions).is_empty() || !lock(&self.queue).is_empty() {
            return Err("An app is using the models: try again when it's done".into());
        }
        for u in self.units().iter().filter(|u| u.loaded && !u.cpu && !self.is_text(&u.id)) {
            if self.busy(&u.id) {
                return Err(format!("{} is working: try again when it's done", u.id));
            }
            self.unload_now(&u.id)?;
        }
        for id in &ids {
            lock(&self.rt).entry(id.clone()).or_default().evicting = true;
        }
        Ok(Reserve { hub: self, ids, _gpu: gpu })
    }

    /// Wait for a model's requests to finish (ours and, for servers others call directly, theirs), up to 10 minutes.
    fn wait_idle(&self, id: &str) {
        {
            let mut rt = lock(&self.rt);
            rt.entry(id.to_string()).or_default().evicting = true;
        }
        let until = Instant::now() + Duration::from_secs(600);
        while Instant::now() < until {
            let ours = lock(&self.rt).get(id).map(|r| r.inflight).unwrap_or(0);
            let theirs = if self.is_text(id) {
                let t = lock(&self.text).clone();
                if t.engine == Engine::Llama { false } else { t.engine.metrics(t.port).map(|m| m.running > 0).unwrap_or(false) }
            } else {
                self.service(id).map(|s| services::state(&s).busy).unwrap_or(false)
            };
            if ours == 0 && !theirs {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn unload_now(&self, id: &str) -> Result<(), String> {
        let _cpu = self.service(id).is_some_and(|s| s.on_cpu()).then(|| lock(&self.cpu));
        self.wait_idle(id);
        let r = if self.is_text(id) {
            let t = lock(&self.text).clone();
            if t.engine.ends() {
                (self.text_cmd)(TextCmd::Unload);
                wait_for(Duration::from_secs(60), || lock(&self.text).health != Some(Server::Ready) && !lock(&self.text).busy);
                Ok(())
            } else {
                let r = strata::unload(t.port);
                if r.is_ok() {
                    lock(&self.text).health = Some(Server::Unloaded);
                }
                r
            }
        } else {
            match self.service(id) {
                Some(s) => services::unload(&s, &self.log_dir),
                None => Ok(()),
            }
        };
        let mut rt = lock(&self.rt);
        let e = rt.entry(id.to_string()).or_default();
        e.evicting = false;
        e.loaded_flag = false;
        r.map_err(|e| format!("couldn't unload {id}: {e}"))
    }

    fn load_now(&self, id: &str, full: bool) -> Result<(), String> {
        if self.is_text(id) {
            self.ensure_text(id)?;
            let t = lock(&self.text).clone();
            if full && !t.engine.ends() && t.health != Some(Server::Ready) {
                strata::load(t.port).map_err(|e| format!("couldn't load {id}: {e}"))?;
                lock(&self.text).health = Some(Server::Ready);
            }
            return Ok(());
        }
        let s = self.service(id).ok_or_else(|| format!("{id} isn't installed"))?;
        crate::log(&format!("gateway: loading {id}"));
        services::load(&s, &self.log_dir)
    }

    /// Have a text model run with another context: its answers in progress finish, then its server starts again.
    fn start_with(&self, id: &str, ctx: u32, app: &str) -> Result<(), String> {
        crate::log(&format!("gateway: {id} with a context of {ctx} for {app}"));
        if self.units_loaded_quick(id) {
            self.wait_idle(id);
        }
        let done = |r: Result<(), String>| {
            lock(&self.rt).entry(id.to_string()).or_default().evicting = false;
            r
        };
        wait_for(Duration::from_secs(600), || !lock(&self.text).busy);
        (self.text_cmd)(TextCmd::Context(id.to_string(), ctx, app.to_string()));
        let took = || { let t = lock(&self.text); t.current == id && near(t.ctx, ctx) };
        if !wait_for(Duration::from_secs(30), took) {
            return done(Err(format!("couldn't start {id} with a context of {ctx}")));
        }
        wait_for(Duration::from_secs(600), || !lock(&self.text).busy);
        let t = lock(&self.text).clone();
        done(if t.health == Some(Server::Down) || !t.failed.is_empty() { Err(format!("{id} didn't start with a context of {ctx}{}", t.why())) } else { Ok(()) })
    }

    /// The text model `id` is current and its server is up (Strata loads the model with the request itself).
    fn ensure_text(&self, id: &str) -> Result<(), String> {
        let ready_or_up = |t: &TextState| match t.health {
            Some(Server::Ready) => true,
            Some(Server::Unloaded) => !t.engine.ends(),
            _ => false,
        };
        let t = lock(&self.text).clone();
        if t.current == id && !t.busy && ready_or_up(&t) {
            return Ok(());
        }
        if t.current != id {
            // (the panel does one step at a time, and wouldn't take this one during another)
            wait_for(Duration::from_secs(600), || !lock(&self.text).busy);
            crate::log(&format!("gateway: switching the text model to {id}"));
            (self.text_cmd)(TextCmd::Switch(id.to_string()));
            if !wait_for(Duration::from_secs(30), || lock(&self.text).current == id) {
                return Err(format!("couldn't switch to {id}"));
            }
        }
        // let a switch / start in progress finish, then start it if it's still down
        wait_for(Duration::from_secs(600), || !lock(&self.text).busy);
        if lock(&self.text).health == Some(Server::Down) || lock(&self.text).health.is_none() {
            (self.text_cmd)(TextCmd::Start);
            wait_for(Duration::from_secs(5), || lock(&self.text).busy);
            wait_for(Duration::from_secs(600), || !lock(&self.text).busy);
        }
        // still loading, or the start failed: the app hears that at once
        let mut down = None;
        wait_for(Duration::from_secs(600), || {
            let t = lock(&self.text);
            if ready_or_up(&t) {
                return true;
            }
            if t.busy || t.health != Some(Server::Down) {
                down = None;
            } else {
                down.get_or_insert_with(Instant::now);
            }
            !t.busy && !t.failed.is_empty() || down.is_some_and(|d| d.elapsed() > ENDED)
        });
        let t = lock(&self.text);
        if ready_or_up(&t) { Ok(()) } else { Err(format!("{id} didn't start{}", t.why())) }
    }

    /// How long nothing used it; never used: since the first time this was asked (that isn't use: `last_used` stays empty).
    fn unused_for(&self, id: &str) -> Duration {
        let mut rt = lock(&self.rt);
        let r = rt.entry(id.to_string()).or_default();
        let seen = *r.seen.get_or_insert_with(Instant::now);
        if r.inflight > 0 { Duration::ZERO } else { r.last_used.unwrap_or(seen).elapsed() }
    }

    /// The user unloaded or stopped the text model: the default one stays away, until one is asked for again.
    pub fn park(&self, on: bool) {
        lock(&self.away).parked = on;
    }

    /// The default text model is being loaded again by itself (nobody needs a notification for that).
    pub fn coming_back(&self) -> bool {
        lock(&self.away).coming
    }

    /// Load the default text model again, once no other model was used for a while. Not beside a full-screen program,
    /// or when other programs left too little of the card. The caller holds the GPU decision.
    fn bring_back(&self, units: &[Unit]) {
        let Some((id, victims)) = self.may_come_back(units) else { return };
        let ready = lock(&self.settings).stays(&id);
        let t = lock(&self.text).clone();
        // (one that stays loaded, but whose server was started to unload it when idle: it starts again without that)
        if !ready || (t.current == id && t.naps) {
            let mut a = lock(&self.away);
            if std::mem::take(&mut a.resting) && !t.failed.is_empty() {
                crate::log(&format!("gateway: the default model waits for the next request: {}", t.failed));
                a.parked = true;
                return;
            }
            a.resting = true;
            drop(a);
            return (self.text_cmd)(TextCmd::Rest(id));
        }
        crate::log(&format!("gateway: no other model in use: loading the default one ({id})"));
        lock(&self.away).coming = true;
        *lock(&self.loading) = id.clone();
        let r = victims.iter().try_for_each(|v| self.unload_now(v)).and_then(|_| self.load_now(&id, true));
        lock(&self.loading).clear();
        let mut a = lock(&self.away);
        a.coming = false;
        if let Err(e) = r {
            crate::log(&format!("gateway: the default model didn't load, so it waits for the next request: {e}"));
            a.parked = true;
        }
    }

    /// The default text model, when it isn't as it should be while no other is used and may be now, and the loaded
    /// models that go for it.
    fn may_come_back(&self, units: &[Unit]) -> Option<(String, Vec<String>)> {
        if self.client() {
            return None; // nothing loads here by itself
        }
        let (after, id, rest) = {
            let s = lock(&self.settings).clone();
            let t = lock(&self.text).clone();
            let Some(m) = t.models.iter().find(|m| s.is_default(&m.id)) else { return None };
            // starting, stopping or loading something (llama.cpp and Basalt say "unloaded" while they load)
            if t.busy || t.health.is_none() || (t.engine.ends() && t.health == Some(Server::Unloaded)) {
                return None;
            }
            let rest = s.rest(&m.id);
            if t.current == m.id && matches!((rest, t.health), (Rest::Standby, Some(Server::Unloaded)) | (Rest::Offline, Some(Server::Down))) {
                lock(&self.away).resting = false;
                return None;
            }
            (Duration::from_secs(s.default_back_min as u64 * 60), m.id.clone(), rest)
        };
        let Some(me) = units.iter().find(|u| u.id == id && !u.loaded) else { return None };
        {
            let a = lock(&self.away);
            if a.parked || a.freed.is_some_and(|t| t.elapsed() < after) {
                return None;
            }
        }
        if !lock(&self.queue).is_empty() || !lock(&self.sessions).is_empty() {
            return None;
        }
        // an app that asks another model's own server directly
        for u in units.iter().filter(|u| u.loaded && !u.cpu) {
            if self.busy(&u.id) {
                lock(&self.rt).entry(u.id.clone()).or_default().last_used = Some(Instant::now());
            }
        }
        let used: HashMap<String, Duration> = lock(&self.rt)
            .iter()
            .filter_map(|(k, r)| if r.inflight > 0 { Some((k.clone(), Duration::ZERO)) } else { r.last_used.max(r.mine).map(|t| (k.clone(), t.elapsed())) })
            .collect();
        if rest != Rest::Ready {
            let other = units.iter().any(|u| !u.cpu && u.id != id && used.get(&u.id).is_some_and(|t| *t < after));
            return (!other && (rest == Rest::Offline || !crate::win::full_screen())).then_some((id, vec![]));
        }
        let Some(victims) = residency::default_back(units, &id, self.room(), after, &|m| used.get(m).copied()) else { return None };
        if crate::win::full_screen() {
            return None;
        }
        if let Some((now, total, _)) = *lock(&self.gpu_now) {
            let others = now - units.iter().filter(|u| u.loaded && !u.cpu).map(|u| u.vram).sum::<f64>();
            if others > 2.5 && others + me.vram > total {
                return None;
            }
        }
        Some((id, victims))
    }

    /// Unload a model on request (POST /x/unload, the panel's ×).
    pub fn unload(&self, id: &str) -> Result<(), String> {
        let _gpu = lock(&self.gpu);
        if self.is_text(id) {
            lock(&self.away).freed = Some(Instant::now());
        }
        self.unload_now(id)
    }

    /// A request is done (`took`: how long, when it's worth showing; leases and queue-only calls aren't).
    fn release(&self, id: &str, app: &str, took: Option<Duration>) {
        let mut rt = lock(&self.rt);
        let r = rt.entry(id.to_string()).or_default();
        r.inflight = r.inflight.saturating_sub(1);
        r.last_used = Some(Instant::now());
        if !partner::is_guest(app) {
            r.mine = r.last_used;
        }
        if let Some(u) = r.by.get_mut(app) {
            u.inflight = u.inflight.saturating_sub(1);
            u.last = Some(Instant::now());
        }
        if let Some(t) = took {
            r.requests += 1;
            r.last_ms = Some(t.as_millis() as u64);
        }
    }

    /// The gateway module was switched off: stop listening, stop the servers the tray started.
    pub fn stop_all(self: &Arc<Self>) {
        self.set_ollama(false);
        let port = self.port();
        self.shutdown();
        if port != 0 {
            // wake the listener so it sees the stop
            let _ = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(500));
            let _ = TcpStream::connect_timeout(&SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)), Duration::from_millis(500));
        }
    }

    /// The panel's "Keep offline": close the gateway, stop the servers the tray started, and have the ones it
    /// didn't start (Comfy Desktop's ComfyUI) let go of their models.
    pub fn stop_everything(self: &Arc<Self>) {
        self.stop_all();
        for s in self.services() {
            if !services::ours(&s, &self.log_dir) && services::state(&s).up {
                let _ = services::unload(&s, &self.log_dir);
            }
        }
    }

    /// Stop the voice and image servers the tray started (at quit).
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        for s in self.services() {
            if services::ours(&s, &self.log_dir) {
                let _ = services::stop(&s, &self.log_dir);
            }
        }
    }

    /// Which model a request names: a text model by id or shown name (else the current one), a service by id.
    fn resolve_text(&self, name: Option<&str>) -> String {
        name.and_then(|n| self.named_text(n)).unwrap_or_else(|| lock(&self.text).current.clone())
    }

    /// The text model with that id or shown name (also as Ollama's apps say it, with ":latest").
    fn named_text(&self, name: &str) -> Option<String> {
        let n = name.trim().to_ascii_lowercase();
        let n = n.strip_suffix(":latest").unwrap_or(&n);
        if n.is_empty() {
            return None;
        }
        let t = lock(&self.text);
        t.models
            .iter()
            .find(|m| {
                let id = m.id.to_ascii_lowercase();
                id == n || m.label.to_ascii_lowercase() == n || plain(&id) == n || m.aliases.iter().any(|a| a.to_ascii_lowercase() == n)
            })
            .map(|m| m.id.clone())
    }

    /// A voice or image server by id; else the default voice (Settings), else the first one installed.
    fn resolve_service(&self, kind: &str, name: Option<&str>) -> Option<Service> {
        let list: Vec<Service> = self.services().into_iter().filter(|s| s.kind == kind).collect();
        let n = name.map(|n| n.trim().to_ascii_lowercase());
        let default = {
            let s = lock(&self.settings);
            match kind { "image" => s.default_image.clone(), "voice" => s.default_voice.clone(), _ => String::new() }
        };
        n.and_then(|n| list.iter().find(|s| s.id.to_ascii_lowercase() == n).cloned())
            .or_else(|| list.iter().find(|s| s.id == default).cloned())
            .or_else(|| list.first().cloned())
    }

    fn port_of(&self, id: &str) -> Option<u16> {
        let t = lock(&self.text);
        if t.models.iter().any(|m| m.id == id) {
            return Some(t.port);
        }
        drop(t);
        self.service(id).map(|s| s.port)
    }

    /// Answering something right now: a request through the gateway, or one the server reports itself.
    pub fn busy(&self, id: &str) -> bool {
        if lock(&self.rt).get(id).map(|r| r.inflight > 0).unwrap_or(false) {
            return true;
        }
        let t = lock(&self.text).clone();
        if t.models.iter().any(|m| m.id == id) {
            if t.current != id || t.health == Some(Server::Down) || t.health.is_none() {
                return false;
            }
            let m = t.engine.metrics(t.port);
            return m.map(|m| m.running > 0).unwrap_or(false);
        }
        self.service(id).map(|s| self.state_recent(&s).busy).unwrap_or(false)
    }

    fn gguf_meta(&self, path: &Path) -> Option<crate::gguf::Meta> {
        let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
        if let Some((t, m)) = lock(&self.gguf).get(path) {
            if *t == modified {
                return Some(m.clone());
            }
        }
        let m = crate::gguf::read(path).ok()?;
        lock(&self.gguf).insert(path.to_path_buf(), (modified, m.clone()));
        Some(m)
    }

    /// Whether a llama.cpp model reads pictures and sound, as it's set now. Null: it can't be told.
    fn senses(&self, m: &crate::config::LlamaModel) -> (Value, Value) {
        match m.senses() {
            Some((file, true)) => match self.gguf_meta(&file) {
                Some(p) => (json!(p.sees), json!(p.hears)),
                None => (json!(true), Value::Null),
            },
            _ if m.args.iter().any(|a| a == "--mmproj-url") => (json!(true), Value::Null),
            _ => (json!(false), json!(false)),
        }
    }

    /// GET /x/info?model=: what an app needs to know about a model, without loading it.
    pub fn info(&self, name: &str) -> Option<Value> {
        let id = self.resolve_known(name)?;
        let text = lock(&self.text).clone();
        if let Some(t) = text.models.iter().find(|m| m.id == id) {
            let settings = lock(&self.settings).clone();
            let some = |c: u32| if c > 0 { json!(c) } else { Value::Null };
            let mut v = json!({
                "id": t.id, "name": t.label, "kind": "text", "backend": t.backend,
                // what it runs with, or would; what the user set; what it was made for; and what fits on the card
                "ctx": some(self.ctx_now(&t.id)), "set_ctx": some(t.ctx), "max_ctx": some(t.cost.max),
                "fits_ctx": t.cost.fits(self.room().vram).map(|f| f.max(t.ctx)), "ctx_can_change": settings.apps_ctx,
                "vision": false, "audio": false, "sampling": {}, "template_flags": [], "thinking": "none",
                "loaded": t.id == text.current && text.health == Some(Server::Ready), "current": t.id == text.current,
            });
            if t.backend == "llama" {
                let name = t.id.strip_prefix(crate::config::LLAMA_PREFIX).unwrap_or(&t.id);
                let m = settings.llama_models.iter().find(|m| m.name == name)?;
                (v["vision"], v["audio"]) = self.senses(m);
                let mut sampling = serde_json::Map::new();
                let mut flags: Vec<(String, String)> = vec![];
                if let Some(meta) = self.gguf_meta(&m.gguf) {
                    v["max_ctx"] = meta.context_length.map(|c| json!(c)).unwrap_or(v["max_ctx"].take());
                    v["arch"] = json!(meta.arch);
                    for (k, x) in &meta.sampling {
                        sampling.insert(k.clone(), num(*x));
                    }
                    flags = meta.chat_template.as_deref().map(crate::gguf::template_flags).unwrap_or_default();
                }
                // what the tray passes llama-server wins over the file's defaults
                for (flag, key) in [("--temp", "temp"), ("--top-p", "top_p"), ("--top-k", "top_k"), ("--min-p", "min_p")] {
                    if let Some(i) = m.args.iter().position(|a| a == flag) {
                        if let Some(x) = m.args.get(i + 1).and_then(|x| x.parse::<f64>().ok()) {
                            sampling.insert(key.into(), num(x));
                        }
                    }
                }
                v["sampling"] = Value::Object(sampling);
                v["thinking"] = json!(if flags.iter().any(|(n, _)| n == "enable_thinking") { "template-flag" } else { "none" });
                v["template_flags"] = json!(flags.iter().map(|(n, d)| json!({ "name": n, "default": template_default(d) })).collect::<Vec<_>>());
            } else if t.backend == "basalt" {
                let m = settings.basalt_models.iter().find(|m| m.name == plain(&t.id))?;
                if let Some(f) = crate::basalt::facts_now(&m.file) {
                    let can = f.can();
                    v["vision"] = json!(m.vision && f.vision > 0);
                    v["arch"] = json!(f.meta.arch);
                    v["sampling"] = Value::Object(f.meta.sampling.iter().map(|(k, x)| (k.clone(), num(*x))).collect());
                    // it takes the same levels as Strata, in each request
                    v["thinking"] = json!(if can.thinks { "strata-effort" } else { "none" });
                }
            } else {
                // Strata: its launch config says whether it reads pictures; effort is per request
                let cfg = crate::win::strata_data()
                    .map(|l| l.join("launch").join(format!("{}.json", t.id)))
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(Value::Null);
                let vision = cfg["vision"].is_object() && cfg["vision"].as_object().map(|o| !o.is_empty()).unwrap_or(false)
                    || cfg["args"].as_array().map(|a| a.iter().any(|x| x == "--vision")).unwrap_or(false);
                v["vision"] = json!(vision);
                v["thinking"] = json!("strata-effort");
            }
            return Some(v);
        }
        let s = self.services().into_iter().find(|s| s.id == id)?;
        Some(json!({ "id": s.id, "name": lock(&self.settings).model_label(&s.id), "kind": s.kind, "backend": s.backend,
                     "large": s.large, "vram_gb": s.vram_gb, "ram_gb": s.ram_gb }))
    }

    /// GET /v1/models: the text models only (chat apps fill their model pickers from this list);
    /// GET /v1/models?all=1: voice and image models too, with what's loaded.
    pub fn models_json_for(&self, all: bool) -> Value {
        let mut v = self.models_json();
        if !all {
            if let Some(a) = v["data"].as_array_mut() {
                a.retain(|m| m["kind"] == "text");
            }
        }
        v
    }

    pub fn models_json(&self) -> Value {
        // for showing only: the regular check's states will do
        let units = self.units_from(true);
        let text = lock(&self.text).clone();
        let services = self.services();
        let data: Vec<Value> = units
            .iter()
            .map(|u| {
                let (kind, label, backend) = match text.models.iter().find(|m| m.id == u.id) {
                    Some(m) => ("text", m.label.clone(), m.backend.clone()),
                    None => {
                        let s = services.iter().find(|s| s.id == u.id);
                        (s.map(|s| s.kind.as_str()).unwrap_or("voice"), u.id.clone(), s.map(|s| s.backend.clone()).unwrap_or_default())
                    }
                };
                json!({
                    "id": u.id, "object": "model", "owned_by": "local", "name": label, "kind": kind,
                    "loaded": u.loaded, "policy": u.policy.key(), "large": u.large,
                    "vram_gb": round1(u.vram), "ram_gb": round1(text.models.iter().find(|m| m.id == u.id).map(|m| m.ram_all).unwrap_or(u.ram)),
                    "current": kind == "text" && u.id == text.current,
                    "default": kind == "text" && lock(&self.settings).is_default(&u.id),
                    "backend": backend, "busy": u.loaded && self.busy(&u.id),
                    "last_app": self.last_app(&u.id).map(|l| l.0), "last_used_s": self.last_app(&u.id).map(|l| l.1),
                })
            })
            .collect();
        let mut data = data;
        for m in data.iter_mut().filter(|m| m["kind"] != "text") {
            if let Some(pc) = m["id"].as_str().and_then(|id| self.also_on(id)) {
                m["also_on"] = json!(pc);
            }
        }
        // each image workflow that says what it takes is a model of its own: "comfyui:quick"
        for s in services.iter().filter(|s| s.backend == "comfy") {
            let dir = lock(&self.settings).comfy_workflows.clone();
            let all = workflows(&dir);
            // it can change pictures sent along
            if let Some(m) = data.iter_mut().find(|m| m["id"] == s.id.as_str()).filter(|_| all.iter().any(|w| w.pictures > 0)) {
                m["takes_images"] = json!(true);
            }
            for w in all {
                if let Some(e) = w.est {
                    data.push(json!({ "id": format!("{}:{}", s.id, w.name), "object": "model", "owned_by": "local", "name": w.label, "kind": "image",
                                      "backend": "comfy", "vram_gb": e.vram, "ram_gb": e.ram, "large": e.large, "takes_images": w.pictures > 0 }));
                }
            }
        }
        // an image app's own models: "swarmui:name"
        for s in services.iter() {
            if let Some((_, m)) = lock(&self.app_models).get(&s.id) {
                data.extend(m.iter().map(|m| json!({ "id": format!("{}:{m}", s.id), "object": "model", "owned_by": "local", "name": m, "kind": "image", "backend": s.backend })));
            }
        }
        data.extend(self.more_json());
        json!({ "object": "list", "data": data })
    }
}

/// A place in line at a model's server; dropping it lets the next one in.
struct Line<'a> {
    hub: &'a Hub,
    n: u64,
}

impl Drop for Line<'_> {
    fn drop(&mut self) {
        lock(&self.hub.lines).retain(|(_, n)| *n != self.n);
    }
}

/// See `Hub::reserve`.
pub struct Reserve<'a> {
    hub: &'a Hub,
    ids: Vec<String>,
    _gpu: std::sync::MutexGuard<'a, ()>,
}

impl Drop for Reserve<'_> {
    fn drop(&mut self) {
        let mut rt = lock(&self.hub.rt);
        for id in &self.ids {
            rt.entry(id.clone()).or_default().evicting = false;
        }
    }
}

/// One request (or lease) counted on a model; dropping it ends the count.
pub struct Guard {
    hub: Arc<Hub>,
    id: String,
    app: String,
    t0: Instant,
    /// counts as a request with a duration (not ComfyUI's queue calls, which return at once)
    timed: bool,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.hub.release(&self.id, &self.app, self.timed.then(|| self.t0.elapsed()));
    }
}

/// A place in the line, given up when dropped.
struct Turn<'a> {
    hub: &'a Hub,
    n: u64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        lock(&self.hub.queue).retain(|t| t.n != self.n);
    }
}

fn wait_for(limit: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + limit;
    loop {
        if ok() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Every 15 s: unload idle auto models, clear the way for a large model loaded from elsewhere,
/// bring the default text model and kept ones back, and end expired leases.
fn tick_loop(hub: Arc<Hub>) {
    let mut was_client = false;
    loop {
        std::thread::sleep(Duration::from_secs(15));
        if hub.stop.load(Ordering::Relaxed) {
            return;
        }
        // leases past their time
        let expired: Vec<(String, String)> = {
            let mut l = lock(&hub.leases);
            let now = Instant::now();
            let gone: Vec<String> = l.iter().filter(|(_, (_, t, _))| *t < now).map(|(k, _)| k.clone()).collect();
            gone.iter().filter_map(|k| l.remove(k).map(|(id, _, app)| (id, app))).collect()
        };
        for (id, app) in expired {
            crate::log(&format!("gateway: lease on {id} expired"));
            hub.release(&id, &app, None);
        }
        lock(&hub.sessions).retain(|_, s| {
            let on = s.until > Instant::now() && s.pid.is_none_or(|p| crate::sys::proc_info(p).is_some());
            if !on {
                crate::log(&format!("gateway: {}'s session ended by itself", s.app));
            }
            on
        });
        lock(&hub.jobs).retain(|j| !j.over() || j.state().1.elapsed() < Duration::from_secs(60));
        let Ok(_gpu) = hub.gpu.try_lock() else { continue }; // a load or unload is under way
        let units = hub.units();
        let settings = lock(&hub.settings).clone();
        for id in residency::crowding(&units) {
            if lock(&hub.rt).get(&id).map(|r| r.inflight).unwrap_or(0) == 0 {
                crate::log(&format!("gateway: a large model is loaded; unloading {id}"));
                let _ = hub.unload_now(&id);
            }
        }
        for u in units.iter().filter(|u| u.loaded && u.policy == Policy::Auto && !hub.is_text(&u.id)) {
            let min = settings.idle_min.get(&u.id).copied().unwrap_or(10);
            let busy = lock(&hub.rt).get(&u.id).map(|r| r.inflight > 0).unwrap_or(false);
            if min > 0 && !busy && u.last_used.elapsed() > Duration::from_secs(min as u64 * 60) {
                crate::log(&format!("gateway: {} idle for {min} min: unloading", u.id));
                let _ = hub.unload_now(&u.id);
            }
        }
        // image apps the tray started and nothing has used for a while: closed (unloaded, they still take RAM)
        for s in hub.services().iter().filter(|s| s.kind == "image") {
            let min = settings.idle_min.get(&s.id).copied().unwrap_or(10);
            let auto = units.iter().any(|u| u.id == s.id && !u.loaded && u.policy == Policy::Auto);
            let quiet = hub.unused_for(&s.id) > Duration::from_secs(min as u64 * 60);
            let kept = lock(&hub.keep_open).get(&s.id).is_some_and(|t| *t > Instant::now());
            if min > 0 && auto && quiet && !kept && services::ours(s, &hub.log_dir) {
                crate::log(&format!("gateway: {} not used for {min} min: closing it", s.id));
                let _ = services::stop(s, &hub.log_dir);
            }
        }
        // the default model on standby or offline, after its own use (Strata does this by itself when it was started that way)
        if let Some(u) = units.iter().find(|u| u.loaded && settings.is_default(&u.id) && !settings.stays(&u.id)) {
            let min = settings.idle_min_of(&u.id).unwrap_or(10);
            let since = { let rt = lock(&hub.rt); rt.get(&u.id).and_then(|r| r.last_used.max(r.mine)) };
            let quiet = since.map(|t| t.elapsed()).unwrap_or_else(|| hub.unused_for(&u.id));
            if min > 0 && quiet > Duration::from_secs(min as u64 * 60) && !hub.busy(&u.id) {
                crate::log(&format!("gateway: {} idle for {min} min: unloading", u.id));
                let _ = hub.unload_now(&u.id);
            }
        }
        // from now on only a client: what's loaded goes, once nothing uses it
        let client = hub.client();
        if client && !std::mem::replace(&mut was_client, client) {
            for u in units.iter().filter(|u| u.loaded && !hub.busy(&u.id)) {
                crate::log(&format!("gateway: this PC is only a client now: unloading {}", u.id));
                let _ = hub.unload_now(&u.id);
            }
        }
        was_client = client;
        hub.bring_back(&hub.units());
        for id in residency::to_restore(&hub.units(), hub.room()) {
            if !hub.is_text(&id) && !client {
                crate::log(&format!("gateway: loading kept model {id} again"));
                if let Err(e) = hub.load_now(&id, true) {
                    crate::log(&format!("gateway: {id}: {e}"));
                }
            }
        }
    }
}

// ---- HTTP ---------------------------------------------------------------------------------------------------

pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    /// The model a request names: in its JSON, else in the address (?model=), else in its form.
    fn model(&self) -> Option<String> {
        self.json()["model"]
            .as_str()
            .map(str::to_string)
            .or_else(|| query(&self.target, "model"))
            .or_else(|| form_field(&self.body, self.header("content-type")?, "model"))
            .filter(|m| !m.trim().is_empty())
    }
    /// The same request without one of OpenAI's own voices, which many apps send unasked: the model picks its voice then,
    /// instead of refusing. A saved voice of that name (`saved`) stays.
    fn without_stock_voice(&self, saved: impl FnOnce() -> Vec<String>) -> Option<Request> {
        const STOCK: [&str; 13] = ["alloy", "ash", "ballad", "cedar", "coral", "echo", "fable", "marin", "nova", "onyx", "sage", "shimmer", "verse"];
        let Value::Object(mut o) = self.json() else { return None };
        let voice = o.get("voice").and_then(Value::as_str)?.to_string();
        if !STOCK.contains(&voice.as_str()) || saved().contains(&voice) {
            return None;
        }
        o.remove("voice");
        Some(Request { method: self.method.clone(), target: self.target.clone(), headers: self.headers.clone(), body: Value::Object(o).to_string().into_bytes() })
    }
    /// The same request with its body naming `id` as the model; None when it does already, or isn't JSON or a form.
    fn naming(&self, id: &str) -> Option<Request> {
        let kind = self.header("content-type").unwrap_or("");
        let body = if let Value::Object(mut o) = self.json() {
            if o.get("model").and_then(Value::as_str) == Some(id) {
                return None;
            }
            o.insert("model".into(), json!(id));
            Value::Object(o).to_string().into_bytes()
        } else {
            let boundary = form_boundary(kind)?;
            match form_part(&self.body, &boundary, "model") {
                Some((a, b)) if self.body[a..b] == *id.as_bytes() => return None,
                Some((a, b)) => [&self.body[..a], id.as_bytes(), &self.body[b..]].concat(),
                None => [format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{id}\r\n").as_bytes(), &self.body].concat(),
            }
        };
        Some(Request { method: self.method.clone(), target: self.target.clone(), headers: self.headers.clone(), body })
    }
    fn is_upgrade(&self) -> bool {
        self.header("upgrade").is_some()
    }
}

/// What separates a multipart form's parts.
fn form_boundary(content_type: &str) -> Option<String> {
    let lower = content_type.trim_start().to_ascii_lowercase();
    if !lower.starts_with("multipart/form-data") {
        return None;
    }
    let content_type = content_type.trim_start();
    let at = lower.find("boundary=")? + 9;
    let b = content_type.get(at..)?.split(';').next()?.trim().trim_matches('"');
    (!b.is_empty()).then(|| b.to_string())
}

/// Where a form's text field has its value (files are skipped).
fn form_part(body: &[u8], boundary: &str, name: &str) -> Option<(usize, usize)> {
    let mark = format!("--{boundary}").into_bytes();
    let find = |from: usize, what: &[u8]| body.get(from..)?.windows(what.len()).position(|w| w == what).map(|i| from + i);
    let mut part = find(0, &mark)? + mark.len();
    while let Some(end) = find(part, &mark) {
        if let Some(head) = find(part, b"\r\n\r\n").filter(|h| *h + 6 <= end) {
            let text = String::from_utf8_lossy(&body[part..head]).to_string();
            let hit = text.lines().filter(|l| l.to_ascii_lowercase().starts_with("content-disposition:")).any(|l| {
                let has = |k: &str| l.split(';').any(|x| x.trim().eq_ignore_ascii_case(k));
                (has(&format!("name=\"{name}\"")) || has(&format!("name={name}"))) && !l.to_ascii_lowercase().contains("filename")
            });
            if hit {
                return Some((head + 4, end - 2));
            }
        }
        part = end + mark.len();
    }
    None
}

/// A short text field of a form.
fn form_field(body: &[u8], content_type: &str, name: &str) -> Option<String> {
    let (a, b) = form_part(body, &form_boundary(content_type)?, name)?;
    (b - a <= 200).then(|| String::from_utf8_lossy(&body[a..b]).trim().to_string())
}

const MAX_BODY: usize = 512 << 20;

/// Read one request: the head, then a Content-Length or chunked body.
#[cfg(test)]
pub fn read_request(r: &mut impl BufRead) -> io::Result<Request> {
    read_request_with(r, || ())
}

fn read_request_with(r: &mut impl BufRead, go_on: impl FnOnce()) -> io::Result<Request> {
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad request line"));
    };
    let (method, target) = (method.to_string(), target.to_string());
    let mut headers = vec![];
    let mut size = 0;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            break;
        }
        size += h.len();
        if size > 64 << 10 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "head too large"));
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut req = Request { method, target, headers, body: vec![] };
    if req.header("expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
        go_on(); // it waits for this before it sends a large body
    }
    if req.header("transfer-encoding").map(|v| v.to_ascii_lowercase().contains("chunked")).unwrap_or(false) {
        loop {
            let mut l = String::new();
            r.read_line(&mut l)?;
            let n = usize::from_str_radix(l.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk"))?;
            if n == 0 {
                let mut end = String::new();
                while r.read_line(&mut end)? > 2 {
                    end.clear();
                }
                break;
            }
            if req.body.len() + n > MAX_BODY {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
            }
            let start = req.body.len();
            req.body.resize(start + n, 0);
            r.read_exact(&mut req.body[start..])?;
            let mut crlf = [0u8; 2];
            r.read_exact(&mut crlf)?;
        }
    } else if let Some(n) = req.header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        if n > MAX_BODY {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
        }
        req.body.resize(n, 0);
        r.read_exact(&mut req.body)?;
    }
    Ok(req)
}

/// The head sent on to a server: the same request for 127.0.0.1:`port`, one request per connection.
pub fn forward_head(req: &Request, port: u16, path: &str) -> String {
    let mut h = format!("{} {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n", req.method, path);
    let upgrade = req.is_upgrade();
    for (k, v) in &req.headers {
        let lk = k.to_ascii_lowercase();
        let hop = matches!(lk.as_str(), "host" | "expect" | "content-length" | "transfer-encoding" | "keep-alive" | "proxy-connection" | "te" | "trailer")
            || (lk == "connection" && !upgrade)
            || lk.starts_with("proxy-");
        if !hop {
            h += &format!("{k}: {v}\r\n");
        }
    }
    if !upgrade {
        h += "Connection: close\r\n";
        if !req.body.is_empty() || matches!(req.method.as_str(), "POST" | "PUT" | "PATCH") {
            h += &format!("Content-Length: {}\r\n", req.body.len());
        }
    }
    h += "\r\n";
    h
}

fn respond(c: &mut TcpStream, code: u16, body: &Value) -> u16 {
    let text = body.to_string();
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        499 => "Client Closed Request",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let _ = write!(c, "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{text}", page_headers(), text.len());
    code
}

/// A picture as it is, or "nothing yet".
fn respond_picture(c: &mut TcpStream, picture: Option<(&'static str, Arc<Vec<u8>>)>) -> u16 {
    let Some((kind, b)) = picture else {
        let _ = write!(c, "HTTP/1.1 204 No Content\r\n{}Cache-Control: no-store\r\nConnection: close\r\n\r\n", page_headers());
        return 204;
    };
    let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\n{}Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", page_headers(), b.len());
    let _ = c.write_all(&b);
    200
}

/// Plain text, so that a browser shows it (Markdown it would download).
fn respond_text(c: &mut TcpStream, text: &str) -> u16 {
    let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{text}", page_headers(), text.len());
    200
}

fn error(c: &mut TcpStream, code: u16, msg: &str) -> u16 {
    respond(c, code, &json!({ "error": { "message": msg, "type": "gateway" } }))
}

/// Send the request to 127.0.0.1:`port` and stream the answer back (websockets both ways). Returns the status.
/// The app closed its connection (e.g. a chat was stopped or closed while its model was loading).
fn client_gone(c: &TcpStream) -> bool {
    if c.set_nonblocking(true).is_err() {
        return false;
    }
    let mut b = [0u8; 1];
    let gone = match c.peek(&mut b) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => e.kind() != io::ErrorKind::WouldBlock,
    };
    let _ = c.set_nonblocking(false);
    gone
}

/// An answer's first bytes (its whole head and maybe some of its body) with `page` in place of the server's own.
fn with_page_headers(head: Vec<u8>, page: &str) -> Vec<u8> {
    let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") else { return head };
    let text = String::from_utf8_lossy(&head[..end]).to_string();
    let mut lines = text.split("\r\n").filter(|l| !l.to_ascii_lowercase().starts_with("access-control-"));
    let mut out = format!("{}\r\n{page}", lines.next().unwrap_or("HTTP/1.1 502 Bad Gateway"));
    for l in lines {
        out += l;
        out += "\r\n";
    }
    out += "\r\n";
    let mut out = out.into_bytes();
    out.extend_from_slice(&head[end + 4..]);
    out
}

fn proxy(c: &mut TcpStream, req: &Request, port: u16, path: &str) -> u16 {
    // the request waited for its model: if the app has gone meanwhile, it isn't sent on at all,
    // so nothing of it reaches the model (or its cache) after the app gave up on it
    if client_gone(c) {
        return 499;
    }
    let Ok(s) = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(5)) else {
        return error(c, 502, &format!("the model's server on port {port} didn't answer"));
    };
    proxy_over(c, req, s, port, path)
}

/// The same over a connection that's already there.
fn proxy_over(c: &mut TcpStream, req: &Request, mut s: TcpStream, port: u16, path: &str) -> u16 {
    let _ = s.set_nodelay(true);
    let _ = c.set_nodelay(true);
    if s.write_all(forward_head(req, port, path).as_bytes()).is_err() || s.write_all(&req.body).is_err() {
        return error(c, 502, "the model's server closed the connection");
    }
    if req.is_upgrade() {
        let (Ok(mut c2), Ok(mut s2)) = (crate::sys::clone_private(c), crate::sys::clone_private(&s)) else { return 502 };
        let up = std::thread::spawn(move || {
            let _ = io::copy(&mut c2, &mut s2);
            let _ = s2.shutdown(Shutdown::Write);
        });
        let _ = io::copy(&mut s, c);
        let _ = c.shutdown(Shutdown::Write);
        let _ = up.join();
        return 101;
    }
    let mut buf = vec![0u8; 64 << 10];
    let mut status = 0u16;
    // for a page: the answer's head first, with our word on who may read it instead of the server's
    let page = page_headers();
    if !page.is_empty() {
        let mut head = vec![];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 64 << 10 {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => head.extend_from_slice(&buf[..n]),
            }
        }
        let head = with_page_headers(head, &page);
        status = std::str::from_utf8(&head[..head.len().min(12)]).ok().and_then(|t| t.split_whitespace().nth(1)).and_then(|v| v.parse().ok()).unwrap_or(502);
        if c.write_all(&head).is_err() {
            return status;
        }
    }
    loop {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if status == 0 {
                    status = std::str::from_utf8(&buf[..n.min(32)]).ok().and_then(|t| t.split_whitespace().nth(1)).and_then(|v| v.parse().ok()).unwrap_or(200);
                }
                if c.write_all(&buf[..n]).is_err() {
                    break; // the app went away: dropping the connection tells the server to stop
                }
            }
        }
    }
    let _ = c.shutdown(Shutdown::Write);
    status
}

/// One HTTP request to 127.0.0.1 with a binary-safe answer (status, body).
pub fn fetch(port: u16, method: &str, path: &str, body: Option<&[u8]>, timeout: Duration) -> Option<(u16, Vec<u8>)> {
    let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(3)).ok()?;
    s.set_read_timeout(Some(timeout)).ok()?;
    let body = body.unwrap_or(&[]);
    let head = format!(
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).ok()?;
    s.write_all(body).ok()?;
    let mut buf = vec![];
    s.read_to_end(&mut buf).ok()?;
    parse_response(&buf)
}

/// A whole HTTP answer: its status and body.
pub fn parse_response(buf: &[u8]) -> Option<(u16, Vec<u8>)> {
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..split]).to_string();
    let code = head.split_whitespace().nth(1)?.parse().ok()?;
    let mut payload = buf[split + 4..].to_vec();
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        payload = dechunk(&payload);
    }
    Some((code, payload))
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    while let Some(i) = b.windows(2).position(|w| w == b"\r\n") {
        let n = usize::from_str_radix(String::from_utf8_lossy(&b[..i]).trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
        if n == 0 || b.len() < i + 2 + n {
            break;
        }
        out.extend_from_slice(&b[i + 2..i + 2 + n]);
        b = &b[(i + 4 + n).min(b.len())..];
    }
    out
}

thread_local! {
    /// The page (its origin) this connection's request came from, when it's one that may read the answer.
    static PAGE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The headers that let that page read the answer.
fn page_headers() -> String {
    PAGE.with(|p| p.borrow().as_ref().map(|o| format!("Access-Control-Allow-Origin: {o}\r\nVary: Origin\r\n")).unwrap_or_default())
}

#[derive(PartialEq, Debug)]
enum Origin {
    /// a page on this PC, or a browser extension or desktop app
    Local,
    Website,
    /// it doesn't say ("null"): may only read (`only_looks`), and a browser won't show the answer to the page
    Unsaid,
}

fn origin_ok(origin: &str, host: &str) -> Origin {
    let o = origin.trim().to_ascii_lowercase();
    if o.is_empty() || o == "null" || o.bytes().any(|b| !(33..127).contains(&b)) {
        return Origin::Unsaid;
    }
    let Some((scheme, rest)) = o.split_once("://") else { return Origin::Unsaid };
    if !matches!(scheme, "http" | "https") {
        return Origin::Local; // chrome-extension, moz-extension, tauri, app, vscode-webview...
    }
    if rest == host.trim().to_ascii_lowercase() {
        return Origin::Local; // its own page, also through sharing
    }
    let name = if rest.starts_with('[') { rest.split(']').next().map(|n| format!("{n}]")).unwrap_or_default() } else { rest.split(':').next().unwrap_or("").to_string() };
    if matches!(name.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "tauri.localhost") || name.ends_with(".localhost") { Origin::Local } else { Origin::Website }
}

/// Is this request addressed to this PC (its Host header)? A website can point its own name at 127.0.0.1 ("DNS rebinding"):
/// to the browser it's then the site's own page, so the Origin fits, or isn't sent at all. Its name is what gives it away.
/// Fine are: no Host (browsers always send one), any IP address, and names no website can have.
fn host_ok(host: &str) -> bool {
    const NOT_PUBLIC: [&str; 7] = [".localhost", ".local", ".internal", ".lan", ".home", ".home.arpa", ".ts.net"];
    let h = host.trim().to_ascii_lowercase();
    if h.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    if let Some(six) = h.strip_prefix('[') {
        return six.split_once(']').and_then(|(ip, _)| ip.split('%').next()).is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok());
    }
    let name = h.split(':').next().unwrap_or("");
    let name = name.strip_suffix('.').unwrap_or(name);
    !name.contains('.') // empty, or a name on this network: "localhost", this PC's own
        || name.parse::<std::net::Ipv4Addr>().is_ok()
        || NOT_PUBLIC.iter().any(|end| name.ends_with(end))
        || crate::share::is_tailnet_name(name)
}

const WRONG_HOST: &str = "this address isn't this PC's own: use its IP address, its name or localhost (a proxy in between should send Host: localhost)";

/// What a page that doesn't say where it's from may do: plain reads, which change nothing. Not a websocket (the page
/// could read it) and not ComfyUI's own address (a read starts it).
fn only_looks(method: &str, upgrade: bool, path: &str) -> bool {
    matches!(method, "GET" | "HEAD") && !upgrade && path != "/comfy" && !path.starts_with("/comfy/")
}

/// Sent by a browser for another site, without saying which: a picture, a script or a followed link.
fn from_elsewhere(req: &Request) -> bool {
    req.header("origin").is_none() && req.header("sec-fetch-site").is_some_and(|v| v.eq_ignore_ascii_case("cross-site"))
}

const NO_ORIGIN: &str = "a page that doesn't say where it's from may only read: serve it from localhost instead";

/// Apps add their own path to the address they're given: put "/v1" in when it was left out, and out when it's there twice.
fn usual_address(target: &str) -> String {
    let (path, rest) = target.find('?').map(|i| target.split_at(i)).unwrap_or((target, ""));
    let mut p = path.to_string();
    while p.starts_with("//") {
        p.remove(0);
    }
    while p.starts_with("/v1/v1/") {
        p = p["/v1".len()..].to_string();
    }
    if p.len() > 1 && p.ends_with('/') && !p.starts_with("/comfy") {
        p.pop();
    }
    const BARE: [&str; 11] = ["/models", "/chat/completions", "/completions", "/responses", "/embeddings", "/messages", "/audio/speech", "/audio/voices",
                              "/audio/transcriptions", "/images/generations", "/models/"];
    if BARE.contains(&p.as_str()) || p.starts_with("/models/") {
        p = format!("/v1{p}");
    }
    p + rest
}

fn handle(hub: &Arc<Hub>, conn: TcpStream) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(120)));
    let Ok(mut c) = crate::sys::clone_private(&conn) else { return };
    let mut reader = BufReader::new(conn);
    let mut c1 = crate::sys::clone_private(&c).ok();
    let mut req = match read_request_with(&mut reader, || {
        if let Some(c) = c1.as_mut() {
            let _ = c.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
    }) {
        Ok(r) => r,
        Err(e) => {
            error(&mut c, 400, &e.to_string());
            return;
        }
    };
    let _ = c.set_read_timeout(None);
    let t0 = Instant::now();
    req.target = usual_address(&req.target);
    let path = req.path().to_string();
    if let Some(host) = req.header("host").filter(|h| !host_ok(h)) {
        error(&mut c, 403, WRONG_HOST);
        let _ = c.shutdown(Shutdown::Write);
        crate::log(&format!("gateway: refused a request for another address ({})", host.chars().take(80).collect::<String>()));
        return;
    }
    // a page in a browser: only this PC's own pages and the user's extensions get in, not any website that's open
    match req.header("origin").map(|o| origin_ok(o, req.header("host").unwrap_or(""))) {
        Some(Origin::Website) => {
            error(&mut c, 403, "websites may not use this PC's models");
            let _ = c.shutdown(Shutdown::Write);
            crate::log(&format!("gateway: refused a website ({})", req.header("origin").unwrap_or("").chars().take(80).collect::<String>()));
            return;
        }
        Some(Origin::Local) => {
            let origin = req.header("origin").unwrap_or("").to_string();
            PAGE.with(|p| *p.borrow_mut() = Some(origin));
            if req.method == "OPTIONS" && !path.starts_with("/comfy") {
                let ask = |h: &str, or: &str| req.header(h).filter(|v| v.len() < 1000 && v.bytes().all(|b| (32..127).contains(&b))).unwrap_or(or).to_string();
                let _ = write!(c, "HTTP/1.1 204 No Content\r\n{}Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: {}\r\nAccess-Control-Allow-Private-Network: true\r\nAccess-Control-Max-Age: 600\r\nConnection: close\r\n\r\n",
                               page_headers(), ask("access-control-request-headers", "content-type, authorization, x-app"));
                let _ = c.shutdown(Shutdown::Write);
                return;
            }
        }
        // any website can make a page that won't say where it's from (a sandboxed frame), and send without reading
        // the answer: such a page may only look
        Some(Origin::Unsaid) if !only_looks(&req.method, req.is_upgrade(), &path) => {
            error(&mut c, 403, NO_ORIGIN);
            let _ = c.shutdown(Shutdown::Write);
            crate::log("gateway: refused a page that doesn't say where it's from");
            return;
        }
        _ => {}
    }
    // a picture or link on a website says no Origin: it may look at ComfyUI when it runs, but not start it
    if (path == "/comfy" || path.starts_with("/comfy/")) && from_elsewhere(&req) {
        let running = hub.services().into_iter().find(|s| s.backend == "comfy").is_some_and(|s| TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], s.port)), Duration::from_millis(400)).is_ok());
        if !running {
            error(&mut c, 403, "another site may not start this: open it yourself");
            let _ = c.shutdown(Shutdown::Write);
            return;
        }
    }
    if req.method == "HEAD" {
        // "are you there?"
        let there = matches!(path.as_str(), "/" | "/health" | "/v1/models" | "/api/tags" | "/api/version");
        let _ = write!(c, "HTTP/1.1 {}\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n", if there { "200 OK" } else { "404 Not Found" }, page_headers());
        let _ = c.shutdown(Shutdown::Write);
        return;
    }
    let (app, pid) = who(hub, &req, &c);
    let (status, model) = route(hub, &mut c, &req, &path, &app, pid);
    // end the connection itself, not just this copy of it
    let _ = c.shutdown(Shutdown::Write);
    // an app looking around every few seconds would fill the log
    let took = t0.elapsed();
    if req.method == "GET" && status < 300 && took < Duration::from_secs(1) && (matches!(path.as_str(), "/" | "/health" | "/v1/models" | "/api/tags" | "/api/ps" | "/api/version") || path.starts_with("/x/")) {
        return;
    }
    // never the request or the answer: just what was asked of whom, and how it went
    crate::log(&format!("gateway {} {} {} {} {} ms ({app})", req.method, path, if model.is_empty() { "-" } else { &model }, status, took.as_millis()));
}

/// The app a request comes from, and its process: the name it gives (X-App), else the program at the other end of
/// the connection. Requests the tray itself passes on come from another device; its Claude tools run as a second tray.
fn who(hub: &Hub, req: &Request, c: &TcpStream) -> (String, Option<u32>) {
    let ours = c.local_addr().map(|a| a.port()).unwrap_or_else(|_| hub.port());
    let pid = c.peer_addr().ok().and_then(|a| if a.is_ipv6() { crate::sys::peer_process6(a.port(), ours) } else { crate::sys::peer_process(a.port(), ours) });
    let given = req.header("x-app").map(turns::clean_name).filter(|n| !n.is_empty()).map(|n| if hub.from_link(req) { n } else { partner::plain_name(n) });
    let name = given.unwrap_or_else(|| match pid {
        Some(p) if p == std::process::id() => "Another device".into(),
        Some(p) => match crate::sys::process_name(p) {
            Some(n) if n.eq_ignore_ascii_case("QwkTray") || n.eq_ignore_ascii_case("QwenTray") => "Claude's tools".into(),
            Some(n) => turns::clean_name(&n),
            None => "An app".into(),
        },
        None => "An app".into(),
    });
    (name, pid.filter(|p| *p != std::process::id()))
}

fn route(hub: &Arc<Hub>, c: &mut TcpStream, req: &Request, path: &str, app: &str, pid: Option<u32>) -> (u16, String) {
    let method = req.method.as_str();
    let ask = Ask::from(app);
    if let Some(done) = ollama::route(hub, c, req, path, &ask) {
        return done;
    }
    if hub.sends_all(&ask) {
        if let Some(done) = partner::client_route(hub, c, req, path, &ask) {
            return done;
        }
    }
    match (method, path) {
        ("GET", "/health") | ("GET", "/") => (respond(c, 200, &json!({ "status": "ok", "gateway": "qwen-tray", "name": "QwkTray" })), String::new()),
        ("GET", p) if p == "/docs" || p == "/llms.txt" || p.starts_with("/docs/") => match crate::docs::at(p) {
            Some(text) => (respond_text(c, &text), String::new()),
            None => (error(c, 404, "no such page: /docs lists them"), String::new()),
        },
        ("GET", "/v1/models") => {
            let all = req.target.split_once('?').map(|(_, q)| q.split('&').any(|kv| kv == "all=1" || kv == "all=true")).unwrap_or(false);
            (respond(c, 200, &hub.models_json_for(all)), String::new())
        }
        ("GET", p) if p.starts_with("/v1/models/") => {
            let id = query(&format!("?id={}", &p["/v1/models/".len()..]), "id").unwrap_or_default();
            let all = hub.models_json_for(true);
            match all["data"].as_array().into_iter().flatten().find(|m| m["id"].as_str().is_some_and(|m| m.eq_ignore_ascii_case(&id))) {
                Some(m) => (respond(c, 200, m), id),
                None => (error(c, 404, &format!("no model called {id}")), String::new()),
            }
        }
        ("POST", "/v1/chat/completions" | "/v1/completions" | "/v1/responses" | "/v1/embeddings" | "/v1/messages") => {
            let body = req.json();
            if let Some(found) = hub.only_there(body["model"].as_str(), "text", &ask) {
                return partner::there_only(hub, c, req, found, &ask);
            }
            let id = hub.resolve_text(body["model"].as_str());
            if id.is_empty() {
                return (error(c, 503, "no text model is set up"), id);
            }
            if let Some(done) = partner::try_there(hub, c, req, &id, &ask) {
                return done;
            }
            let guard = match hub.acquire(&id, &ask, &|| !client_gone(c)) {
                Ok(g) => g,
                Err(e) => return (error(c, 503, &e), id),
            };
            let port = hub.port_of(&id).unwrap_or(0);
            // Basalt answers only to the name it was started with, whatever the app called it
            let named = if Engine::of(&id) == Engine::Basalt { req.naming(plain(&id)) } else { None };
            let st = proxy(c, named.as_ref().unwrap_or(req), port, &req.target);
            drop(guard);
            (st, id)
        }
        // speech, and speech to text: JSON or a form, passed on as it is
        ("POST", "/v1/audio/speech" | "/v1/audio/transcriptions") => {
            let (kind, none) = if path == "/v1/audio/speech" { ("voice", "no voice model is installed") } else { ("hearing", "no speech-to-text model is installed") };
            if let Some(found) = hub.only_there(req.model().as_deref(), kind, &ask) {
                return partner::there_only(hub, c, req, found, &ask);
            }
            let Some(s) = hub.resolve_service(kind, req.model().as_deref()) else {
                return (error(c, 503, none), String::new());
            };
            if let Some(done) = partner::try_there(hub, c, req, &s.id, &ask) {
                return done;
            }
            let guard = match hub.acquire(&s.id, &ask, &|| !client_gone(c)) {
                Ok(g) => g,
                Err(e) => return (error(c, 503, &e), s.id),
            };
            let Some(line) = hub.line(&s.id, &|| !client_gone(c)) else { return (499, s.id) };
            // audio.cpp wants the name it was started with, whatever the app called it ("whisper-1", nothing at all)
            let named = if s.backend == "audiocpp" { req.naming(&s.id) } else { None };
            let named = named.or_else(|| req.without_stock_voice(|| services::voices(&s).into_iter().map(|v| v.0).collect()));
            let st = proxy(c, named.as_ref().unwrap_or(req), s.port, &req.target);
            drop(line);
            drop(guard);
            (st, s.id)
        }
        // the voices each voice model can speak with, without loading any
        ("GET", "/v1/audio/voices") => {
            let want = query(&req.target, "model");
            let mut voices = vec![];
            let mut models = vec![];
            for s in hub.services().into_iter().filter(|s| s.kind == "voice" && want.as_deref().is_none_or(|w| w.eq_ignore_ascii_case(&s.id))) {
                let v = services::voices(&s);
                models.push(json!({ "id": s.id, "name": lock(&hub.settings).model_label(&s.id), "voices": v.len(), "default": s.id == lock(&hub.settings).default_voice }));
                voices.extend(v.into_iter().map(|(id, about)| json!({ "id": id, "name": id, "model": s.id, "description": about })));
            }
            let (v, m) = hub.more_voices(want.as_deref());
            voices.extend(v);
            models.extend(m);
            (respond(c, 200, &json!({ "voices": voices, "models": models })), String::new())
        }
        // how much memory there is, and how much a model could have
        ("GET", "/x/memory") => {
            let ram = crate::sys::ram();
            let gpu = *lock(&hub.gpu_now);
            let taken: f64 = hub.units_from(true).iter().filter(|u| u.loaded).map(|u| u.vram).sum();
            let room = hub.room();
            (respond(c, 200, &json!({
                "vram": gpu.map(|(used, total, shared)| json!({ "used_gb": round1(used), "total_gb": round1(total), "free_gb": round1((total - used).max(0.0)), "spilled_gb": round1(shared) })),
                "ram": { "used_gb": round1(ram.used), "total_gb": round1(ram.total), "free_gb": round1((ram.total - ram.used).max(0.0)) },
                "models": { "vram_gb": round1(taken), "vram_room_gb": round1((room.vram - taken).max(0.0)), "vram_most_gb": round1(room.vram), "ram_room_gb": round1(room.ram_free) }
            })), String::new())
        }
        ("POST", "/v1/images/generations") => {
            let body = req.json();
            let s = hub.resolve_service("image", body["model"].as_str().and_then(|m| m.split(':').next()));
            if s.is_none() && !hub.sends_all(&ask) && hub.only_there(body["model"].as_str(), "image", &ask).is_none() {
                return (error(c, 503, "no image app is set up"), String::new());
            }
            let name = s.as_ref().map(|s| s.id.clone()).unwrap_or_else(|| "a picture".into());
            let id = req.header("x-job").or(body["job"].as_str()).map(str::to_string).unwrap_or_else(lease_id);
            if !jobs::valid_id(&id) || lock(&hub.jobs).iter().any(|j| j.id == id) {
                return (error(c, 400, "a job id is up to 64 letters, digits, - or _, and used once"), name);
            }
            let job = Job::new(id, app, body["model"].as_str().unwrap_or(&name));
            lock(&hub.jobs).push(job.clone());
            let alive = || !job.cancelled() && !client_gone(c);
            let r = partner::picture(hub, req, s.as_ref(), &body, &ask, &job, &alive).unwrap_or_else(|| match &s {
                Some(s) if s.backend == "comfy" => images(hub, s, &body, &ask, &job, &alive),
                Some(s) => other_images(hub, s, &body, &ask, &job, &alive),
                None => Err((503, "no image app is set up".into())),
            });
            match r {
                Ok(v) => {
                    job.set("done");
                    (respond(c, 200, &v), name)
                }
                Err((code, e)) => {
                    job.set(if code == 499 { "cancelled" } else { "failed" });
                    (error(c, code, &e), name)
                }
            }
        }
        (_, p) if p == "/comfy" || p.starts_with("/comfy/") => {
            let Some(s) = hub.services().into_iter().find(|s| s.backend == "comfy") else {
                return (error(c, 503, "ComfyUI isn't set up"), String::new());
            };
            let rest = req.target.strip_prefix("/comfy").unwrap_or("/");
            let rest = if rest.is_empty() { "/" } else { rest };
            // only queuing a workflow needs the GPU (and may unload other models); the rest just needs ComfyUI running
            let gpu = req.method == "POST" && rest.starts_with("/prompt");
            let guard = if gpu {
                match hub.acquire(&s.id, &ask, &|| !client_gone(c)) {
                    Ok(mut g) => {
                        g.timed = false; // queuing returns at once; the picture is made after
                        Some(g)
                    }
                    Err(e) => return (error(c, 503, &e), s.id),
                }
            } else {
                if let Err(e) = services::start(&s, &hub.log_dir, Duration::from_secs(180)) {
                    return (error(c, 503, &e), s.id);
                }
                None
            };
            let st = proxy(c, req, s.port, rest);
            drop(guard);
            (st, s.id)
        }
        ("GET", "/x/info") | ("GET", "/x/busy") => {
            let name = query(&req.target, "model").unwrap_or_default();
            if name.is_empty() {
                return (error(c, 400, "say which model: ?model=..."), String::new());
            }
            if path == "/x/busy" {
                let Some(id) = hub.resolve_known(&name) else {
                    return (error(c, 404, &format!("no model called {name}")), String::new());
                };
                let inflight = lock(&hub.rt).get(&id).map(|r| r.inflight).unwrap_or(0);
                let last = hub.last_app(&id);
                return (respond(c, 200, &json!({ "model": id, "busy": hub.busy(&id), "inflight": inflight,
                    "last_app": last.as_ref().map(|l| l.0.clone()), "last_used_s": last.map(|l| l.1) })), id);
            }
            match hub.info(&name).or_else(|| hub.more_info(&name)) {
                Some(v) => {
                    let id = v["id"].as_str().unwrap_or("").to_string();
                    (respond(c, 200, &v), id)
                }
                None => (error(c, 404, &format!("no model called {name}")), String::new()),
            }
        }
        // a picture's progress, and stopping it: only the app that asked for it
        (m, p) if p == "/x/jobs" || p.starts_with("/x/jobs/") => {
            let id = p.trim_start_matches("/x/jobs").trim_start_matches('/');
            let (id, preview) = id.strip_suffix("/preview").map(|id| (id, true)).unwrap_or((id, false));
            let mine: Vec<Arc<Job>> = lock(&hub.jobs).iter().filter(|j| j.app == app).cloned().collect();
            if id.is_empty() {
                return (respond(c, 200, &json!({ "jobs": mine.iter().map(|j| j.json()).collect::<Vec<_>>() })), String::new());
            }
            let Some(j) = mine.into_iter().find(|j| j.id == id) else { return (error(c, 404, "no such job"), String::new()) };
            if preview {
                if m != "GET" {
                    return (error(c, 404, "not a gateway path"), String::new());
                }
                return (respond_picture(c, j.preview()), j.model.clone());
            }
            if m == "DELETE" {
                j.cancel();
            }
            (respond(c, 200, &j.json()), j.model.clone())
        }
        // "I'm working" / "I'm done": keeps this app's models between its requests (see turns.rs)
        ("POST", "/x/session") => {
            let id = lease_id();
            lock(&hub.sessions).insert(id.clone(), Session { app: app.into(), until: Instant::now() + Duration::from_secs(LEASE_SECS), pid, started: Instant::now() });
            crate::log(&format!("gateway: {app} started a session"));
            (respond(c, 200, &json!({ "session": id, "app": app, "expires_in": LEASE_SECS })), String::new())
        }
        (m, p) if p.starts_with("/x/session/") && (m == "POST" || m == "DELETE") => {
            let id = p.trim_start_matches("/x/session/");
            let mut l = lock(&hub.sessions);
            let ok = match (m, l.get_mut(id)) {
                ("POST", Some(s)) => {
                    s.until = Instant::now() + Duration::from_secs(LEASE_SECS);
                    true
                }
                ("DELETE", Some(_)) => l.remove(id).is_some(),
                _ => false,
            };
            drop(l);
            if !ok {
                return (error(c, 404, "no such session (it may have ended)"), String::new());
            }
            (respond(c, 200, &json!({ "session": id, "ended": m == "DELETE", "expires_in": if m == "DELETE" { 0 } else { LEASE_SECS } })), String::new())
        }
        // what loading a model would unload, and who'd be in the way
        ("GET", "/x/plan") => {
            let name = query(&req.target, "model").unwrap_or_default();
            if let Some((id, v)) = hub.plan_there(&name, query(&req.target, "voice").filter(|v| !v.is_empty()), &ask) {
                return (respond(c, 200, &v), id);
            }
            let (base, workflow) = name.split_once(':').filter(|(b, _)| hub.service(b).is_some()).map(|(b, w)| (b.to_string(), Some(w.to_string()))).unwrap_or((name.clone(), None));
            let Some(id) = hub.resolve_known(&base) else {
                return (error(c, 404, &format!("no model called {name}")), String::new());
            };
            let est = hub.workflow_est(&id, workflow.as_deref());
            let ctx = query(&req.target, "ctx").and_then(|c| c.parse().ok());
            if let Some(Err((_, why, fits))) = ctx.map(|c| hub.ctx_allowed(&id, c)) {
                return (respond(c, 200, &json!({ "model": id, "can_load": false, "reason": why, "fits_ctx": fits, "would_unload": [], "waits_for": [] })), id);
            }
            (respond(c, 200, &hub.preview(&id, &Ask { est, ctx, ..ask })), id)
        }
        // who has the GPU and who's waiting for it
        ("GET", "/x/queue") => {
            // with usage kept private, an app sees only its own
            let mine = |a: &str| hub.open() || a == app;
            let working: Vec<String> = lock(&hub.sessions).values().map(|s| s.app.clone()).filter(|a| mine(a)).collect();
            let waiting: Vec<Value> = hub.waiting().iter().filter(|w| mine(&w.app)).map(|w| json!({ "app": w.app, "model": w.model, "waits_for": hub.shown(w.waits_for.clone()), "seconds": w.secs })).collect();
            (respond(c, 200, &json!({ "sessions": working, "waiting": waiting, "one_app": hub.rules().one_app, "hold_s": hub.rules().hold.as_secs() })), String::new())
        }
        ("POST", "/x/load") | ("POST", "/x/unload") => {
            let body = req.json();
            let Some(name) = body["model"].as_str().filter(|m| !m.trim().is_empty()) else {
                return (error(c, 400, "say which model: {\"model\": \"...\"}"), String::new());
            };
            // on the other PC it loads with the first request
            if let Some(v) = hub.more_info(name).filter(|_| path == "/x/load") {
                return (respond(c, 200, &json!({ "model": v["id"], "loaded": v["loaded"], "on": v["on"] })), name.into());
            }
            let Some(id) = hub.resolve_known(name) else {
                return (error(c, 404, &format!("no model called {name}")), String::new());
            };
            // "ctx": with this context, from the start or by starting it again
            let ctx = match &body["ctx"] {
                Value::Null => None,
                v if path == "/x/load" => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                    Some(n) => match hub.ctx_allowed(&id, n) {
                        Ok(()) => Some(n),
                        Err((code, why, fits)) => return (respond(c, code, &json!({ "error": { "message": why, "type": "gateway" }, "fits_ctx": fits })), id),
                    },
                    None => return (error(c, 400, "ctx is a whole number of tokens, like 65536"), id),
                },
                _ => None,
            };
            let r = if path == "/x/load" {
                let ask = Ask { full: true, no_wait: body["wait"].as_bool() == Some(false), ctx, ..ask };
                hub.acquire(&id, &ask, &|| !client_gone(c)).map(drop)
            } else {
                hub.unload(&id)
            };
            match r {
                Ok(()) => {
                    let mut v = json!({ "model": id, "loaded": path == "/x/load" });
                    if path == "/x/load" && hub.is_text(&id) {
                        v["ctx"] = json!(hub.ctx_now(&id));
                    }
                    (respond(c, 200, &v), id)
                }
                Err(e) => (error(c, 409, &e), id),
            }
        }
        // the image apps themselves, for a program that shows their own pages
        ("GET", "/x/apps") => {
            let apps: Vec<Value> = hub.services().iter().filter(|s| s.kind == "image").map(|s| json!({ "id": s.id, "name": if s.label.is_empty() { &s.id } else { &s.label }, "backend": s.backend, "port": s.port, "running": hub.state_recent(s).up })).collect();
            (respond(c, 200, &json!({ "apps": apps })), String::new())
        }
        ("POST", p) if p.starts_with("/x/apps/") && p.ends_with("/open") => {
            let id = query(&format!("?id={}", p["/x/apps/".len()..].trim_end_matches("/open").trim_end_matches('/')), "id").unwrap_or_default();
            let Some(s) = hub.service(&id).filter(|s| s.kind == "image") else {
                return (error(c, 404, &format!("no image app called {id}")), String::new());
            };
            lock(&hub.keep_open).insert(s.id.clone(), Instant::now() + STAYS);
            // (without a model: that waits until something is drawn, with a lease)
            match services::start(&s, &hub.log_dir, Duration::from_secs(300)) {
                Ok(()) => (respond(c, 200, &json!({ "id": s.id, "port": s.port, "stays_s": STAYS.as_secs() })), s.id),
                Err(e) => (error(c, 503, &e), s.id),
            }
        }
        // the pages add-ons have
        ("GET", "/x/pages") => (respond(c, 200, &json!({ "pages": crate::addons::pages() })), String::new()),
        ("POST", "/x/lease") => {
            let body = req.json();
            let Some(name) = body["model"].as_str().filter(|m| !m.trim().is_empty()) else {
                return (error(c, 400, "say which model: {\"model\": \"...\"}"), String::new());
            };
            let Some(id) = hub.resolve_known(name) else {
                return (error(c, 404, &format!("no model called {name}")), String::new());
            };
            match hub.acquire(&id, &ask, &|| !client_gone(c)) {
                Ok(_) if client_gone(c) => (499, id),
                Ok(g) => {
                    std::mem::forget(g); // the lease holds the count until it ends
                    let lease = lease_id();
                    lock(&hub.leases).insert(lease.clone(), (id.clone(), Instant::now() + Duration::from_secs(LEASE_SECS), app.to_string()));
                    let url = hub.port_of(&id).map(|_| format!("http://127.0.0.1:{}{}", hub.port(), if hub.service(&id).map(|s| s.backend == "comfy").unwrap_or(false) { "/comfy" } else { "/v1" }));
                    (respond(c, 200, &json!({ "lease": lease, "model": id, "url": url, "expires_in": LEASE_SECS })), id)
                }
                Err(e) => (error(c, 503, &e), id),
            }
        }
        (m, p) if p.starts_with("/x/lease/") && (m == "POST" || m == "DELETE") => {
            let lease = p.trim_start_matches("/x/lease/").to_string();
            let mut l = lock(&hub.leases);
            match (m, l.get_mut(&lease)) {
                ("POST", Some(entry)) => {
                    entry.1 = Instant::now() + Duration::from_secs(LEASE_SECS);
                    let id = entry.0.clone();
                    drop(l);
                    (respond(c, 200, &json!({ "lease": lease, "model": id, "expires_in": LEASE_SECS })), id)
                }
                ("DELETE", Some(_)) => {
                    let (id, by) = l.remove(&lease).map(|x| (x.0, x.2)).unwrap_or_default();
                    drop(l);
                    hub.release(&id, &by, None);
                    (respond(c, 200, &json!({ "lease": lease, "ended": true })), id)
                }
                _ => (error(c, 404, "no such lease (it may have expired)"), String::new()),
            }
        }
        // anything else under /v1 goes to the current text model's server as it is (no loading)
        (_, p) if p.starts_with("/v1/") || p == "/props" || p == "/slots" => {
            let t = lock(&hub.text).clone();
            if t.health.unwrap_or(Server::Down) == Server::Down {
                return (error(c, 503, "the text model isn't running"), t.current);
            }
            (proxy(c, req, t.port, &req.target), t.current)
        }
        _ => (error(c, 404, "not a gateway path"), String::new()),
    }
}

impl Hub {
    /// A model of any kind by id or name.
    /// A model of any kind by its exact id or shown name; None when nothing has that name
    /// (the /x/ calls answer 404 then, instead of acting on the current model).
    fn resolve_known(&self, name: &str) -> Option<String> {
        let n = name.trim().to_ascii_lowercase();
        if n.is_empty() {
            return None;
        }
        if let Some(s) = self.services().into_iter().find(|s| s.id.to_ascii_lowercase() == n) {
            return Some(s.id);
        }
        let t = lock(&self.text);
        t.models
            .iter()
            .find(|m| {
                let id = m.id.to_ascii_lowercase();
                id == n || m.label.to_ascii_lowercase() == n || plain(&id) == n
                    || m.aliases.iter().any(|a| a.to_ascii_lowercase() == n)
            })
            .map(|m| m.id.clone())
    }
}

/// A query parameter, percent-decoded.
fn query(target: &str, key: &str) -> Option<String> {
    let q = target.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| {
            let b = v.as_bytes();
            let mut out = vec![];
            let mut i = 0;
            while i < b.len() {
                match b[i] {
                    b'%' if i + 2 < b.len() => {
                        if let Ok(x) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                            out.push(x);
                            i += 3;
                            continue;
                        }
                        out.push(b'%');
                    }
                    b'+' => out.push(b' '),
                    c => out.push(c),
                }
                i += 1;
            }
            String::from_utf8_lossy(&out).into_owned()
        })
    })
}

/// 64.0 -> 64, 0.95 -> 0.95
fn num(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 1e15 { json!(x as i64) } else { json!(x) }
}

/// A template default as JSON: false / true / numbers stay typed, anything else is a string.
fn template_default(d: &str) -> Value {
    match d {
        "false" | "False" => json!(false),
        "true" | "True" => json!(true),
        "none" | "None" | "" => Value::Null,
        _ => d.parse::<f64>().map(|n| json!(n)).unwrap_or_else(|_| json!(d)),
    }
}

pub fn lease_id() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    format!("{:x}{:x}", t.as_nanos() as u64, std::process::id())
}

// ---- images through ComfyUI ---------------------------------------------------------------------------------

/// Fill a workflow template: a string that is exactly "{{name}}" becomes the value (a number stays a number),
/// "{{name}}" inside a longer string is replaced as text.
pub fn fill(v: &mut Value, vars: &HashMap<&str, Value>) {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if let Some(name) = t.strip_prefix("{{").and_then(|t| t.strip_suffix("}}")) {
                if let Some(x) = vars.get(name.split(':').next().unwrap_or("").trim()) {
                    *v = x.clone();
                    return;
                }
            }
            if s.contains("{{") {
                let mut out = s.clone();
                for (k, x) in vars {
                    let text = match x {
                        Value::String(t) => t.clone(),
                        other => other.to_string(),
                    };
                    out = out.replace(&format!("{{{{{k}}}}}"), &text);
                    // "{{name:default}}" inside text too
                    while let Some(i) = out.find(&format!("{{{{{k}:")) {
                        let Some(j) = out[i..].find("}}") else { break };
                        out.replace_range(i..i + j + 2, &text);
                    }
                }
                *s = out;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| fill(x, vars)),
        Value::Object(o) => o.values_mut().for_each(|x| fill(x, vars)),
        _ => {}
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0 + 0.0 // never "-0.0"
}

/// Pictures from an app reached at its address (SwarmUI, OpenAI-compatible).
fn other_images(hub: &Arc<Hub>, s: &Service, body: &Value, ask: &Ask, job: &Arc<Job>, alive: &dyn Fn() -> bool) -> Result<Value, (u16, String)> {
    if body["images"].as_array().is_some_and(|a| !a.is_empty()) {
        return Err((400, "changing a picture only works with ComfyUI so far".into()));
    }
    let prompt = body["prompt"].as_str().unwrap_or("").to_string();
    if prompt.trim().is_empty() {
        return Err((400, "prompt is empty".into()));
    }
    let (w, h) = picture_size(body);
    let seed = body["seed"].as_u64().unwrap_or_else(random_seed);
    let p = image_apps::Picture {
        prompt,
        negative: body["negative_prompt"].as_str().unwrap_or("").into(),
        width: w,
        height: h,
        seed,
        steps: body["steps"].as_u64().map(|x| x.clamp(1, 100)),
        guidance: body["guidance"].as_f64(),
        n: body["n"].as_u64().unwrap_or(1).clamp(1, 4),
        model: body["model"].as_str().and_then(|m| m.split_once(':')).map(|(_, m)| m.to_string()),
    };
    let _guard = hub.acquire(&s.id, ask, alive).map_err(|e| (if alive() { 503 } else { 499 }, e))?;
    if !alive() {
        return Err((499, "cancelled".into()));
    }
    job.set("drawing");
    let made = image_apps::make(&s.backend, s.port, &p, alive)?;
    let data: Vec<Value> = made.iter().map(|b| json!({ "b64_json": base64(&strip_png_text(b)) })).collect();
    let created = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    Ok(json!({ "created": created, "data": data, "seed": seed, "job": job.id }))
}

/// "1024x768", kept to what image models take.
fn picture_size(body: &Value) -> (u32, u32) {
    let (w, h) = body["size"].as_str().and_then(|s| s.split_once('x')).and_then(|(a, b)| Some((a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?))).unwrap_or((1024, 1024));
    let snap = |x: u32| (x.clamp(256, 2048) / 64) * 64;
    (snap(w), snap(h))
}

fn random_seed() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64 % 1_000_000_000_000).unwrap_or(1)
}

/// A picture workflow in the folder. Its file may say what it takes, under "_tray":
/// {"label": "Quick", "vram_gb": 4, "ram_gb": 3, "large": false}. One that isn't large can run beside a chat model.
struct Workflow {
    name: String,
    label: String,
    est: Option<Est>,
    /// how many pictures it takes to work from (0: it draws from text only)
    pictures: usize,
}

fn workflow_meta(name: &str, wf: &Value) -> Workflow {
    let t = &wf["_tray"];
    let est = t["vram_gb"].as_f64().filter(|v| *v > 0.0 && *v < 200.0).map(|vram| Est {
        vram,
        ram: t["ram_gb"].as_f64().unwrap_or(2.0).max(0.0),
        large: t["large"].as_bool().unwrap_or(vram > 8.0),
    });
    Workflow { name: name.into(), label: t["label"].as_str().map(turns::clean_name).filter(|l| !l.is_empty()).unwrap_or_else(|| name.into()), est, pictures: pictures::takes(wf) }
}

fn workflows(dir: &Path) -> Vec<Workflow> {
    let mut v: Vec<Workflow> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("json")))
        .filter_map(|p| {
            let wf: Value = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
            Some(workflow_meta(&p.file_stem()?.to_string_lossy(), &wf))
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// The workflow for a request with `count` pictures: the one asked for if it takes pictures, else the first that does.
fn picture_workflow(all: &[Workflow], name: &str, count: usize) -> Result<String, String> {
    let w = all.iter().find(|w| w.name == name && w.pictures > 0).or_else(|| all.iter().find(|w| w.pictures > 0));
    match w {
        None => Err("no workflow here changes pictures: one needs {{image}} in its Load Image node".into()),
        Some(w) if w.pictures < count => Err(format!("the workflow \"{}\" takes at most {} picture{}", w.name, w.pictures, if w.pictures == 1 { "" } else { "s" })),
        Some(w) => Ok(w.name.clone()),
    }
}

impl Hub {
    /// What a workflow takes (`name` None: the default one). None when its file doesn't say.
    fn workflow_est(&self, id: &str, name: Option<&str>) -> Option<Est> {
        self.service(id).filter(|s| s.backend == "comfy")?;
        let (dir, default) = {
            let st = lock(&self.settings);
            (st.comfy_workflows.clone(), st.comfy_workflow.clone())
        };
        let name = name.unwrap_or(&default);
        workflows(&dir).into_iter().find(|w| w.name == name)?.est
    }
}

/// Stop a picture: out of the queue, or interrupted if it's being drawn. Only this one, never another app's.
fn cancel_picture(port: u16, id: &str) {
    let _ = fetch(port, "POST", "/queue", Some(json!({ "delete": [id] }).to_string().as_bytes()), Duration::from_secs(5));
    let _ = fetch(port, "POST", "/interrupt", Some(json!({ "prompt_id": id }).to_string().as_bytes()), Duration::from_secs(5));
    // until it really stopped, the GPU isn't free
    wait_for(Duration::from_secs(20), || match fetch(port, "GET", "/queue", None, Duration::from_secs(5)) {
        Some((200, q)) => !String::from_utf8_lossy(&q).contains(id),
        _ => true,
    });
}

fn images(hub: &Arc<Hub>, s: &Service, body: &Value, ask: &Ask, job: &Arc<Job>, alive: &dyn Fn() -> bool) -> Result<Value, (u16, String)> {
    let (dir, default_name) = {
        let st = lock(&hub.settings);
        (st.comfy_workflows.clone(), st.comfy_workflow.clone())
    };
    // "model": "comfyui:quick", or "workflow": "quick"
    let picked = body["model"].as_str().and_then(|m| m.split_once(':')).map(|(_, w)| w);
    let mut name = body["workflow"].as_str().or(picked).unwrap_or(&default_name).to_string();
    if name.contains(['/', '\\']) || name.contains("..") {
        return Err((400, "bad workflow name".into()));
    }
    let sent = pictures::sent(body).map_err(|e| (400, e))?;
    if !sent.is_empty() {
        name = picture_workflow(&workflows(&dir), &name, sent.len()).map_err(|e| (400, e))?;
    }
    let file = dir.join(format!("{name}.json"));
    let text = std::fs::read_to_string(&file).map_err(|_| (503, format!("no image workflow {} yet: add one there (ComfyUI's 'Export (API)' with {{{{prompt}}}} and the other fields marked)", file.display())))?;
    let mut wf: Value = serde_json::from_str(&text).map_err(|e| (500, format!("{} isn't valid JSON: {e}", file.display())))?;
    let Workflow { est, pictures: takes, .. } = workflow_meta(&name, &wf);
    if takes > 0 && sent.is_empty() {
        return Err((400, format!("the workflow \"{name}\" changes a picture: send one along in \"images\"")));
    }
    if let Some(o) = wf.as_object_mut() {
        o.remove("_tray"); // ours, not a node
    }
    let prompt = body["prompt"].as_str().unwrap_or("").to_string();
    if prompt.trim().is_empty() {
        return Err((400, "prompt is empty".into()));
    }
    let (w, h) = picture_size(body);
    let seed = body["seed"].as_u64().unwrap_or_else(random_seed);
    let mut vars: HashMap<&str, Value> = HashMap::new();
    vars.insert("prompt", json!(prompt));
    vars.insert("negative", json!(body["negative_prompt"].as_str().unwrap_or("")));
    vars.insert("width", json!(w));
    vars.insert("height", json!(h));
    vars.insert("seed", json!(seed));
    vars.insert("batch", json!(body["n"].as_u64().unwrap_or(1).clamp(1, 4)));
    if let Some(st) = body["steps"].as_u64() {
        vars.insert("steps", json!(st.clamp(1, 100)));
    }
    if let Some(g) = body["guidance"].as_f64() {
        vars.insert("cfg", json!(g));
    }
    pictures::drop_missing(&mut wf, sent.len()); // (before the prompt is in: that may say anything)
    let guard = hub.acquire(&s.id, &Ask { est, ..ask.clone() }, alive).map_err(|e| (if alive() { 503 } else { 499 }, e))?;
    if !alive() {
        return Err((499, "cancelled".into()));
    }
    // deleted again when this function ends, however it does
    let uploads = pictures::Uploads::send(s.port, s.model.clone(), &sent).map_err(|e| (502, e))?;
    for i in 0..uploads.len() {
        vars.insert(pictures::name(i), json!(uploads.value(i)));
    }
    fill(&mut wf, &vars);
    if wf.to_string().contains("{{") {
        // fields the request didn't give (steps, cfg) keep the template's own defaults: "{{steps:20}}"
        fill_defaults(&mut wf);
    }
    let client = lease_id();
    let _steps = jobs::Listener::open(s.port, &client, job.clone());
    // previews while it draws, for this picture only
    let payload = json!({ "prompt": wf, "client_id": client, "extra_data": { "preview_method": "auto" } }).to_string();
    let (code, out) = fetch(s.port, "POST", "/prompt", Some(payload.as_bytes()), Duration::from_secs(30)).ok_or((502, "ComfyUI didn't answer".to_string()))?;
    let out: Value = serde_json::from_slice(&out).unwrap_or(Value::Null);
    if code != 200 {
        let why = out["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| out.to_string());
        return Err((502, format!("ComfyUI refused the workflow: {why}")));
    }
    let id = out["prompt_id"].as_str().unwrap_or("").to_string();
    job.set("drawing");
    let until = Instant::now() + Duration::from_secs(900);
    let entry = loop {
        // the app went away or stopped it: don't draw a picture nobody gets
        if !alive() {
            cancel_picture(s.port, &id);
            forget_picture(s, &id);
            return Err((499, "cancelled".into()));
        }
        if Instant::now() > until {
            cancel_picture(s.port, &id);
            forget_picture(s, &id);
            return Err((504, "the image took over 15 minutes".into()));
        }
        std::thread::sleep(Duration::from_millis(500));
        if let Some((200, h)) = fetch(s.port, "GET", &format!("/history/{id}"), None, Duration::from_secs(10)) {
            let v: Value = serde_json::from_slice(&h).unwrap_or(Value::Null);
            if let Some(e) = v.get(&id) {
                if e["status"]["completed"].as_bool() == Some(true) || e["status"]["status_str"].as_str() == Some("error") || e.get("outputs").map(|o| o.as_object().map(|m| !m.is_empty()).unwrap_or(false)).unwrap_or(false) {
                    break e.clone();
                }
            }
        }
    };
    drop(guard);
    if entry["status"]["status_str"].as_str() == Some("error") {
        let _ = fetch(s.port, "POST", "/history", Some(json!({ "delete": [id] }).to_string().as_bytes()), Duration::from_secs(5));
        return Err((502, "ComfyUI failed on this workflow (see its log)".into()));
    }
    let mut data = vec![];
    let comfy_dir = s.model.clone();
    if let Some(outputs) = entry["outputs"].as_object() {
        for node in outputs.values() {
            for img in node["images"].as_array().into_iter().flatten() {
                let file = img["filename"].as_str().unwrap_or("");
                let sub = img["subfolder"].as_str().unwrap_or("");
                let kind = img["type"].as_str().unwrap_or("output");
                let q = format!("/view?filename={}&subfolder={}&type={}", url_encode(file), url_encode(sub), url_encode(kind));
                if let Some((200, bytes)) = fetch(s.port, "GET", &q, None, Duration::from_secs(60)) {
                    data.push(json!({ "b64_json": base64(&strip_png_text(&bytes)) }));
                }
                remove_output(&comfy_dir, kind, sub, file);
            }
        }
    }
    // ComfyUI's own record of the job, prompt included
    let _ = fetch(s.port, "POST", "/history", Some(json!({ "delete": [id] }).to_string().as_bytes()), Duration::from_secs(5));
    if data.is_empty() {
        return Err((502, "the workflow finished without an image (does it end in Save Image or Preview Image?)".into()));
    }
    let created = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    Ok(json!({ "created": created, "data": data, "seed": seed, "job": job.id }))
}

/// Remove what a stopped picture left: files it had already written, and ComfyUI's record of it (prompt included).
fn forget_picture(s: &Service, id: &str) {
    if let Some((200, h)) = fetch(s.port, "GET", &format!("/history/{id}"), None, Duration::from_secs(5)) {
        let v: Value = serde_json::from_slice(&h).unwrap_or(Value::Null);
        for node in v[id]["outputs"].as_object().into_iter().flat_map(|o| o.values()) {
            for img in node["images"].as_array().into_iter().flatten() {
                remove_output(&s.model, img["type"].as_str().unwrap_or("output"), img["subfolder"].as_str().unwrap_or(""), img["filename"].as_str().unwrap_or(""));
            }
        }
    }
    let _ = fetch(s.port, "POST", "/history", Some(json!({ "delete": [id] }).to_string().as_bytes()), Duration::from_secs(5));
}

/// "{{steps:20}}" -> 20 for fields a request left out.
fn fill_defaults(v: &mut Value) {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if let Some(inner) = t.strip_prefix("{{").and_then(|t| t.strip_suffix("}}")) {
                if let Some((_, d)) = inner.split_once(':') {
                    *v = d.trim().parse::<f64>().ok().map(|n| if n.fract() == 0.0 { json!(n as i64) } else { json!(n) }).unwrap_or_else(|| json!(d.trim()));
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(fill_defaults),
        Value::Object(o) => o.values_mut().for_each(fill_defaults),
        _ => {}
    }
}

/// Delete an image ComfyUI saved, from Comfy Desktop's output folder or ComfyUI's temp folder.
pub fn remove_output(comfy_dir: &Path, kind: &str, sub: &str, file: &str) {
    if file.is_empty() || file.contains(['/', '\\']) || sub.contains("..") {
        return;
    }
    let mut dirs = vec![comfy_dir.join(kind)];
    if let Some(local) = crate::win::local_data() {
        dirs.push(local.join("Comfy-Desktop").join("ComfyUI-Shared").join(kind));
    }
    for d in dirs {
        let p = if sub.is_empty() { d.join(file) } else { d.join(sub).join(file) };
        if p.is_file() {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn url_encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// PNGs from ComfyUI carry the whole workflow and prompt in text chunks: drop those.
pub fn strip_png_text(b: &[u8]) -> Vec<u8> {
    const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !b.starts_with(SIG) {
        return b.to_vec();
    }
    let mut out = SIG.to_vec();
    let mut i = 8;
    while i + 12 <= b.len() {
        let len = u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
        let end = i + 12 + len;
        if end > b.len() {
            break;
        }
        let kind = &b[i + 4..i + 8];
        if !matches!(kind, b"tEXt" | b"iTXt" | b"zTXt") {
            out.extend_from_slice(&b[i..end]);
        }
        i = end;
    }
    out
}

pub fn base64(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for ch in b.chunks(3) {
        let n = (ch[0] as u32) << 16 | (*ch.get(1).unwrap_or(&0) as u32) << 8 | *ch.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if ch.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if ch.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

pub fn unbase64(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    };
    let mut out = vec![];
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes().filter_map(val) {
        acc = acc << 6 | c as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn test_hub(hold: u32) -> Hub {
        let mut settings = Settings::default();
        settings.hold_secs = hold;
        Hub {
            settings: Mutex::new(settings),
            log_dir: std::env::temp_dir(),
            text: Mutex::new(TextState::default()),
            rt: Mutex::new(HashMap::new()),
            gpu: Mutex::new(()),
            cpu: Mutex::new(()),
            ollama: Mutex::new(Default::default()),
            lines: Mutex::new(vec![]),
            leases: Mutex::new(HashMap::new()),
            loading: Mutex::new(String::new()),
            loading_cpu: Mutex::new(String::new()),
            away: Mutex::new(Away::default()),
            keep_open: Mutex::new(HashMap::new()),
            queue: Mutex::new(vec![]),
            tickets: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
            jobs: Mutex::new(vec![]),
            app_models: Mutex::new(HashMap::new()),
            gpu_now: Mutex::new(None),
            vram_total: 12.0,
            stop: AtomicBool::new(false),
            port: Mutex::new(0),
            text_cmd: Box::new(|_| {}),
            snap: Mutex::new(vec![]),
            busy_snap: Mutex::new(vec![]),
            state_snap: Mutex::new(HashMap::new()),
            two: Default::default(),
            gguf: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn websites_stay_out_and_local_pages_get_in() {
        for ok in ["http://localhost:3000", "http://127.0.0.1:8080", "https://[::1]:5173", "chrome-extension://abcdef", "tauri://localhost", "http://tauri.localhost", "app://obsidian.md"] {
            assert_eq!(origin_ok(ok, "127.0.0.1:8090"), Origin::Local, "{ok}");
        }
        for no in ["https://example.com", "http://localhost.evil.com", "http://127.0.0.1.evil.com", "http://192.168.1.9:8090", "https://evil.com:8090"] {
            assert_eq!(origin_ok(no, "127.0.0.1:8090"), Origin::Website, "{no}");
        }
        assert_eq!(origin_ok("https://pc.tail1.ts.net", "pc.tail1.ts.net"), Origin::Local, "its own page through sharing");
        assert_eq!(origin_ok("null", ""), Origin::Unsaid);
        let page = "Access-Control-Allow-Origin: http://localhost:3000\r\nVary: Origin\r\n";
        let out = with_page_headers(b"HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: \r\nContent-Type: a\r\n\r\nbody".to_vec(), page);
        assert_eq!(String::from_utf8(out).unwrap(), format!("HTTP/1.1 200 OK\r\n{page}Content-Type: a\r\n\r\nbody"));
    }

    #[test]
    fn only_addresses_of_this_pc() {
        for ok in ["", "127.0.0.1:8090", "127.0.0.1", "localhost:11434", "LOCALHOST", "localhost.", "app.localhost:8090", "[::1]:8090", "[::1]", "::1", "[fe80::1%25eth0]:8090", "0.0.0.0:8090",
                   "host.docker.internal:8090", "192.168.1.9:8090", "MY-PC:8090", "my-pc.local:8090", "my-pc.lan", "100.64.0.10:8090", "my-pc:8090", "my-pc.tail1.ts.net:8090", "My-PC.Tail1.ts.net.:8090"] {
            assert!(host_ok(ok), "{ok}");
        }
        for no in ["evil.com", "evil.com:8090", "EVIL.com.:8090", "127.0.0.1.evil.com:8090", "localhost.evil.com", "host.docker.internal.evil.com", "ts.net.evil.com", "evilts.net", "evil.xn--p1ai", "[evil.com]:8090", "[::1"] {
            assert!(!host_ok(no), "{no}");
        }
    }

    /// Real requests to a real listener, also through the LAN forwarder.
    #[test]
    fn a_website_that_points_its_name_here_stays_out() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let hub = Arc::new(test_hub(60));
            for c in l.incoming().flatten() {
                let h = hub.clone();
                std::thread::spawn(move || handle(&h, c));
            }
        });
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let shared = free.local_addr().unwrap().port();
        drop(free);
        let _lan = crate::share::Lan::start(std::net::Ipv4Addr::LOCALHOST, shared, port).unwrap();
        let ask = |port: u16, line: &str, heads: &str| {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.write_all(format!("{line} HTTP/1.1\r\n{heads}\r\n").as_bytes()).unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out
        };
        for p in [port, shared] {
            for (line, heads) in [
                ("GET /v1/models", "Host: evil.com:8090\r\n"), // a page's own GET says no Origin
                ("GET /v1/models", "Host: evil.com:8090\r\nOrigin: http://evil.com:8090\r\n"),
                ("POST /x/session", "Host: evil.com:8090\r\nOrigin: http://evil.com:8090\r\n"),
                ("POST /x/session", "Host: evil.com:8090\r\nOrigin: null\r\n"),
                ("OPTIONS /v1/models", "Host: evil.com:8090\r\nOrigin: http://evil.com:8090\r\n"),
                ("GET /comfy/ws", "Host: evil.com:8090\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n"),
                ("GET /api/tags", "Host: evil.com:11434\r\n"),
            ] {
                let out = ask(p, line, heads);
                assert!(out.starts_with("HTTP/1.1 403") && !out.contains("Access-Control"), "{line} {heads}: {out}");
            }
            for heads in ["", "Host: 127.0.0.1:8090\r\n", "Host: localhost:8090\r\nOrigin: http://localhost:3000\r\n", "Host: 127.0.0.1:8090\r\nOrigin: chrome-extension://abc\r\n",
                          "Host: host.docker.internal:8090\r\n", "Host: 192.168.1.9:8090\r\nOrigin: http://192.168.1.9:8090\r\n", "Host: my-pc:8090\r\n",
                          "Host: my-pc.tail1.ts.net:8090\r\nOrigin: http://my-pc.tail1.ts.net:8090\r\n"] {
                let out = ask(p, "GET /v1/models", heads);
                assert!(out.starts_with("HTTP/1.1 200"), "{heads}: {out}");
                assert_eq!(out.contains("Access-Control-Allow-Origin"), heads.contains("Origin"), "{heads}");
            }
            // a sandboxed frame on any website says "null": it may read, and nothing else
            let host = "Host: 127.0.0.1:8090\r\n";
            let null = format!("{host}Origin: null\r\n");
            let elsewhere = format!("{host}Sec-Fetch-Site: cross-site\r\n");
            for (line, heads) in [("POST /x/session", &null), ("POST /v1/chat/completions", &null), ("DELETE /x/session/a", &null), ("OPTIONS /x/session", &null),
                                  ("POST /api/chat", &null), ("GET /comfy/", &null), ("GET /comfy/view?filename=a.png", &elsewhere)] {
                let out = ask(p, line, heads);
                assert!(out.starts_with("HTTP/1.1 403"), "{line} {heads}: {out}");
            }
            let out = ask(p, "GET /ws", &format!("{null}Connection: Upgrade\r\nUpgrade: websocket\r\n"));
            assert!(out.starts_with("HTTP/1.1 403"), "{out}");
            for (line, heads) in [("GET /v1/models", &null), ("GET /v1/models", &elsewhere), ("POST /x/session", &host.to_string())] {
                let out = ask(p, line, heads);
                assert!(!out.starts_with("HTTP/1.1 403"), "{line} {heads}: {out}");
            }
        }
    }

    #[test]
    fn addresses_as_apps_write_them() {
        for (a, b) in [("/chat/completions", "/v1/chat/completions"), ("/v1/v1/models?all=1", "/v1/models?all=1"), ("/models/", "/v1/models"), ("/v1/models/", "/v1/models"),
                       ("//v1/chat/completions", "/v1/chat/completions"), ("/models/llama:x", "/v1/models/llama:x"), ("/health", "/health"), ("/", "/"), ("/comfy/", "/comfy/"), ("/x/jobs/a", "/x/jobs/a")] {
            assert_eq!(usual_address(a), b);
        }
    }

    #[test]
    fn a_large_upload_is_told_to_go_on() {
        let raw = b"POST /v1/audio/transcriptions HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\nhi";
        let mut told = false;
        let r = read_request_with(&mut &raw[..], || told = true).unwrap();
        assert!(told && r.body == b"hi" && !forward_head(&r, 1, "/x").to_ascii_lowercase().contains("expect"));
    }

    #[test]
    fn a_request_is_given_the_name_its_server_knows() {
        let req = |kind: &str, body: &str| Request { method: "POST".into(), target: "/".into(), headers: vec![("content-type".into(), kind.into())], body: body.as_bytes().to_vec() };
        let form = "multipart/form-data; boundary=\"Q\"";
        let file = "--Q\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\nDATA\r\n";
        let whisper = format!("{file}--Q\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n--Q--\r\n");
        let r = req(form, &whisper).naming("parakeet").unwrap();
        assert_eq!((r.model().as_deref(), r.body == whisper.replace("whisper-1", "parakeet").as_bytes()), (Some("parakeet"), true));
        assert!(r.naming("parakeet").is_none());
        assert_eq!(req(form, &format!("{file}--Q--\r\n")).naming("parakeet").unwrap().model().as_deref(), Some("parakeet"), "none given");
        assert_eq!(req("application/json", "{\"model\":\"tts-1\",\"input\":\"hi\"}").naming("drama-3").unwrap().json(), json!({ "model": "drama-3", "input": "hi" }));
        assert!(req("text/plain", "hi").naming("x").is_none());
        let say = |v: &str| req("application/json", &json!({ "input": "hi", "voice": v }).to_string());
        assert_eq!(say("alloy").without_stock_voice(Vec::new).unwrap().json(), json!({ "input": "hi" }));
        assert!(say("alloy").without_stock_voice(|| vec!["alloy".into()]).is_none(), "the user's own voice");
        assert!(say("my voice").without_stock_voice(Vec::new).is_none());
    }

    #[test]
    fn a_form_says_which_model() {
        let form = |body: &str| Request {
            method: "POST".into(),
            target: "/v1/audio/transcriptions".into(),
            headers: vec![("Content-Type".into(), "multipart/form-data; boundary=XyZ".into())],
            body: body.as_bytes().to_vec(),
        };
        let file = "--XyZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"model\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\r\nname=\"model\"\r\n\r\nnope\r\n";
        let r = form(&format!("{file}--XyZ\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nparakeet\r\n--XyZ--\r\n"));
        assert_eq!(r.model().as_deref(), Some("parakeet"));
        let mut r = form(&format!("{file}--XyZ--\r\n"));
        assert_eq!(r.model(), None);
        r.target += "?model=breeze";
        assert_eq!(r.model().as_deref(), Some("breeze"), "the address counts when the form doesn't say");
        r.body = br#"{"model":"drama-3"}"#.to_vec();
        assert_eq!(r.model().as_deref(), Some("drama-3"));
        for bad in ["", "--XyZ", "--XyZ\r\n\r\n", "garbage"] {
            assert_eq!(form(bad).model(), None);
        }
    }

    #[test]
    fn one_at_a_time_in_the_order_they_came() {
        let hub = Arc::new(test_hub(60));
        let first = hub.line("breeze", &|| true).unwrap();
        assert!(hub.line("drama-3", &|| true).is_some(), "another model has its own line");
        assert!(hub.line("breeze", &|| false).is_none(), "an app that gave up leaves the line");
        let (h, t) = (hub.clone(), Instant::now());
        let next = std::thread::spawn(move || h.line("breeze", &|| true).map(|_| t.elapsed()));
        std::thread::sleep(Duration::from_millis(200));
        drop(first);
        assert!(next.join().unwrap().unwrap() >= Duration::from_millis(200));
        assert!(lock(&hub.lines).is_empty());
    }

    #[test]
    fn the_speed_test_waits_for_nobody_and_nobody_gets_in() {
        let hub = Arc::new(test_hub(60));
        let r = hub.reserve(vec!["m".into()]).ok().unwrap();
        assert!(lock(&hub.rt)["m"].evicting && hub.gpu.try_lock().is_err());
        assert!(hub.reserve(vec![]).is_err());
        drop(r);
        assert!(!lock(&hub.rt)["m"].evicting && hub.gpu.try_lock().is_ok());
        lock(&hub.sessions).insert("s".into(), Session { app: "agent".into(), until: Instant::now() + Duration::from_secs(60), pid: None, started: Instant::now() });
        assert!(hub.reserve(vec![]).err().unwrap().contains("using"));
    }

    #[test]
    fn strata_full_names_reach_their_preset() {
        let hub = test_hub(60);
        let m = |id: &str, alias: &str| TextModel {
            id: id.into(), label: id.into(), vram: 11.0, ram: 16.0, ram_all: 16.0, large: true, backend: "strata".into(), ctx: 65536,
            aliases: vec![alias.into()], cost: Default::default(),
        };
        {
            let mut t = lock(&hub.text);
            t.current = "llama:gpt-oss-20b".into();
            t.models = vec![m("qwen4-35b", "qwen4-35b-a3b-custom"), m("qwen4-35b-q4", "qwen4-35b-a3b-custom-q4")];
        }
        assert_eq!(hub.resolve_text(Some("qwen4-35b-a3b-custom")), "qwen4-35b");
        assert_eq!(hub.resolve_text(Some("Qwen4-35B-A3B-custom-q4")), "qwen4-35b-q4");
        assert_eq!(hub.resolve_text(Some("qwen4-35b")), "qwen4-35b");
        // anything else still goes to the current model
        assert_eq!(hub.resolve_text(Some("something-else")), "llama:gpt-oss-20b");
    }

    fn with_model(hold: u32, loaded: bool) -> Arc<Hub> {
        let hub = test_hub(hold);
        let m = |id: &str| TextModel { id: id.into(), label: id.into(), vram: 6.0, ram: 0.0, ram_all: 0.0, large: true, backend: "strata".into(), ctx: 0, aliases: vec![], cost: Default::default() };
        *lock(&hub.text) = TextState { current: "a".into(), health: Some(if loaded { Server::Ready } else { Server::Unloaded }), models: vec![m("a"), m("b")], ..Default::default() };
        Arc::new(hub)
    }

    #[test]
    #[cfg(windows)] // (Linux has its own test, in linux/mod.rs)
    fn apps_see_files_without_their_folders() {
        for (said, told) in [
            (r"C:\Users\some one\my models\a b.basalt: C:\Users\some one\my models\a b.basalt: version 0", "a b.basalt: a b.basalt: version 0"),
            (r"error: D:\m\é\x.gguf has no MTP drafter", "error: x.gguf has no MTP drafter"),
            ("see \"C:\\a\\llama.log\".\nmore", "see \"llama.log\".\nmore"),
            (r"C:\a\b.gguf D:\c\d.gguf", "b.gguf d.gguf"),
            (r"it's in C:\", "it's in "),
            (r"é:\ and :\ stay", r"é:\ and :\ stay"),
            ("at http://127.0.0.1:8110: refused", "at http://127.0.0.1:8110: refused"),
            ("", ""),
        ] {
            assert_eq!(without_folders(said), told);
        }
    }

    #[test]
    fn a_failed_start_is_told_at_once() {
        for why in ["error: no such file", ""] {
            let (tx, rx) = std::sync::mpsc::channel::<TextCmd>();
            let tx = Mutex::new(tx);
            let mut hub = test_hub(0);
            hub.text_cmd = Box::new(move |c| { let _ = lock(&tx).send(c); });
            *lock(&hub.text) = TextState { current: "a".into(), engine: Engine::Llama, health: Some(Server::Down), failed: "an older one".into(), ..Default::default() };
            let hub = Arc::new(hub);
            let h = hub.clone();
            std::thread::spawn(move || {
                assert!(matches!(rx.recv(), Ok(TextCmd::Start)));
                {
                    let mut t = lock(&h.text);
                    (t.busy, t.failed) = (true, String::new()); // as the tray does
                }
                std::thread::sleep(Duration::from_millis(700));
                let mut t = lock(&h.text);
                (t.busy, t.failed) = (false, why.into());
            });
            let t = Instant::now();
            let e = hub.ensure_text("a").unwrap_err();
            assert_eq!(e, if why.is_empty() { "a didn't start".to_string() } else { format!("a didn't start: {why}") });
            assert!(t.elapsed() < Duration::from_secs(8));
        }
    }

    /// A gateway with two llama.cpp models, and a stand-in for the tray that starts them as told. 0.125 GB per 1K.
    fn with_tray(hold: u32) -> (Arc<Hub>, Arc<Mutex<Vec<String>>>) {
        let (tx, rx) = std::sync::mpsc::channel::<TextCmd>();
        let tx = Mutex::new(tx);
        let mut hub = test_hub(hold);
        hub.text_cmd = Box::new(move |c| { let _ = lock(&tx).send(c); });
        let cost = CtxCost { base: 3.0, full: 0.125, swa: 0.0, window: 0, max: 131_072 };
        let m = |id: &str| TextModel { id: id.into(), label: id.into(), vram: 5.0, ram: 0.5, ram_all: 0.5, large: false, backend: "strata".into(), ctx: 16_384, aliases: vec![], cost };
        *lock(&hub.text) = TextState { current: "a".into(), engine: Engine::Llama, health: Some(Server::Ready), ctx: 16_384, models: vec![m("a"), m("b")], ..Default::default() };
        let hub = Arc::new(hub);
        let did: Arc<Mutex<Vec<String>>> = Arc::default();
        let (h, d) = (Arc::downgrade(&hub), did.clone());
        std::thread::spawn(move || {
            while let Ok(c) = rx.recv() {
                let Some(h) = h.upgrade() else { return };
                let mut t = lock(&h.text);
                match c {
                    TextCmd::Context(id, ctx, app) => {
                        assert_eq!(lock(&h.rt).get(&id).map_or(0, |r| r.inflight), 0, "nothing is cut off");
                        lock(&d).push(format!("{id} {ctx} for {app}"));
                        (t.current, t.ctx, t.busy, t.health) = (id, ctx, true, Some(Server::Unloaded));
                        drop(t);
                        std::thread::sleep(Duration::from_millis(150));
                        let mut t = lock(&h.text);
                        (t.busy, t.health) = (false, Some(Server::Ready));
                    }
                    TextCmd::Switch(id) => {
                        lock(&d).push(format!("{id} as set"));
                        t.ctx = 16_384;
                        t.current = id;
                    }
                    TextCmd::Rest(_) => unreachable!("no default model here"),
                    TextCmd::Unload => (t.health, t.ctx) = (Some(Server::Down), 0),
                    TextCmd::Start => (t.health, t.ctx) = (Some(Server::Ready), 16_384),
                }
            }
        });
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        listen(hub.clone(), port);
        assert!(wait_for(Duration::from_secs(3), || hub.port() != 0));
        (hub, did)
    }

    fn call(hub: &Hub, method: &str, path: &str, body: Value) -> (u16, Value) {
        let b = body.to_string();
        let (code, out) = fetch(hub.port(), method, path, (method == "POST").then_some(b.as_bytes()), Duration::from_secs(20)).unwrap();
        (code, serde_json::from_slice(&out).unwrap_or(Value::Null))
    }

    #[test]
    fn what_a_context_takes_and_what_fits() {
        let c = CtxCost { base: 3.0, full: 0.125, swa: 0.0, window: 0, max: 131_072 };
        assert_eq!(c.vram_at(16_384), Some(5.0));
        assert_eq!(c.fits(11.0), Some(65_536));
        assert_eq!(c.fits(100.0), Some(131_072), "never more than it was made for");
        assert_eq!(c.fits(1.0), Some(0));
        // a sliding window stops growing
        let w = CtxCost { full: 0.0, swa: 0.125, window: 8192, ..c };
        assert_eq!((w.vram_at(4096), w.vram_at(65_536)), (Some(3.5), Some(4.0)));
        assert_eq!((CtxCost::default().vram_at(4096), CtxCost::default().fits(11.0)), (None, None));
    }

    #[test]
    fn the_docs_are_there_to_read() {
        let (hub, _) = with_tray(0);
        let get = |path: &str| fetch(hub.port(), "GET", path, None, Duration::from_secs(20)).map(|(code, b)| (code, String::from_utf8(b).unwrap())).unwrap();
        let (code, list) = get("/docs");
        assert!(code == 200 && list.contains("](gateway.md)"), "{list}");
        assert_eq!(get("/llms.txt"), get("/docs/"));
        assert!(get("/docs/gateway.md").1.contains("/x/load"));
        assert_eq!(get("/docs/nothing.md").0, 404);
    }

    #[test]
    fn an_app_loads_a_model_with_the_context_it_wants() {
        let (hub, did) = with_tray(0);
        // another one, from the start
        let (code, v) = call(&hub, "POST", "/x/load", json!({ "model": "b", "ctx": 32768 }));
        assert_eq!((code, &v["ctx"], &v["loaded"]), (200, &json!(32768), &json!(true)), "{v}");
        // it has that already: nothing starts again
        assert_eq!(call(&hub, "POST", "/x/load", json!({ "model": "b", "ctx": 32768 })).0, 200);
        assert_eq!(call(&hub, "POST", "/x/load", json!({ "model": "b" })).1["ctx"], 32768, "without one: as it is");
        assert!(lock(&did).len() == 1 && lock(&did)[0].starts_with("b 32768 for "), "{:?}", lock(&did));
        // more, then less
        assert_eq!(call(&hub, "POST", "/x/load", json!({ "model": "b", "ctx": 65536 })).1["ctx"], 65536);
        assert_eq!(call(&hub, "POST", "/x/load", json!({ "model": "b", "ctx": 8192 })).1["ctx"], 8192);
        assert_eq!(lock(&did).len(), 3);
        // what it runs with, what the user set, and what could be had
        let i = call(&hub, "GET", "/x/info?model=b", Value::Null).1;
        assert_eq!((&i["ctx"], &i["set_ctx"], &i["fits_ctx"], &i["max_ctx"]), (&json!(8192), &json!(16384), &json!(65536), &json!(131072)), "{i}");
        // unloaded: the user's again
        assert_eq!(call(&hub, "POST", "/x/unload", json!({ "model": "b" })).0, 200);
        assert_eq!(call(&hub, "GET", "/x/info?model=b", Value::Null).1["ctx"], 16384);
    }

    #[test]
    fn a_context_that_cant_be_had_is_refused_with_the_reason() {
        let (hub, did) = with_tray(0);
        let ask = |ctx: Value| call(&hub, "POST", "/x/load", json!({ "model": "a", "ctx": ctx }));
        let (code, v) = ask(json!(98304));
        assert_eq!((code, &v["fits_ctx"]), (409, &json!(65536)), "{v}");
        assert!(ask(json!(200_000)).1["error"]["message"].as_str().unwrap().contains("131072"));
        for bad in [json!(0), json!(500), json!("64K"), json!(-1), json!(1.5)] {
            assert_eq!(ask(bad.clone()).0, 400, "{bad}");
        }
        let p = call(&hub, "GET", "/x/plan?model=a&ctx=98304", Value::Null).1;
        assert_eq!((&p["can_load"], &p["fits_ctx"]), (&json!(false), &json!(65536)));
        lock(&hub.settings).apps_ctx = false;
        assert_eq!(ask(json!(32768)).0, 403);
        assert_eq!(call(&hub, "POST", "/x/load", json!({ "model": "a" })).0, 200, "loading it as it's set is still fine");
        assert!(lock(&did).is_empty());
    }

    #[test]
    fn a_context_change_waits_for_whoever_uses_the_model() {
        let (hub, did) = with_tray(60);
        let busy = hub.count("a", &Ask::from("chat"));
        // seen beforehand: it's in its own way, and who's in it
        let ask = Ask { ctx: Some(32_768), ..Ask::from("code") };
        let p = hub.preview("a", &ask);
        assert_eq!((&p["would_unload"][0]["id"], &p["waits_for"], &p["needs_vram_gb"]), (&json!("a"), &json!(["chat"]), &json!(7.0)), "{p}");
        let e = hub.acquire("a", &Ask { no_wait: true, ..ask.clone() }, &|| true).err().unwrap();
        assert!(e.contains("chat is using"), "{e}");
        // the app itself never waits for its turn, only for its own answer to finish
        let h = hub.clone();
        let t = std::thread::spawn(move || h.acquire("a", &Ask { ctx: Some(32_768), ..Ask::from("chat") }, &|| true).map(drop));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!t.is_finished() && lock(&did).is_empty(), "an answer is being written");
        assert!(hub.join("a", &Ask::from("chat")).is_none(), "nothing new starts on it meanwhile");
        drop(busy);
        t.join().unwrap().unwrap();
        assert_eq!(*lock(&did), ["a 32768 for chat"]);
        assert!(hub.join("a", &Ask::from("chat")).is_some(), "and it goes on");
    }

    #[test]
    fn at_least_never_makes_it_smaller() {
        let (hub, _) = with_tray(0);
        let want = |n: Option<u64>| hub.ctx_wanted("a", &Ask { ctx: hub.ctx_at_least("a", n), at_least: true, ..Ask::from("x") });
        assert_eq!(want(None), None);
        assert_eq!(want(Some(2048)), None, "what Ollama's apps send without thinking");
        assert_eq!(want(Some(16_384)), None);
        assert_eq!(want(Some(40_000)), Some(40_000));
        assert_eq!(want(Some(1 << 40)), Some(65_536), "as much as can be had");
        lock(&hub.settings).apps_ctx = false;
        assert_eq!(want(Some(40_000)), None);
    }

    #[test]
    fn the_default_text_model_comes_back_by_itself() {
        let hub = with_model(5, false);
        lock(&hub.settings).policy.insert("b".into(), "keep".into());
        let back = || hub.may_come_back(&hub.units()).map(|b| b.0);
        hub.unused_for("a");
        assert_eq!(back().as_deref(), Some("b"), "nothing was used since the start");
        assert!(hub.units().iter().all(|u| u.policy == Policy::Auto), "other models may push it out");
        // while another answers, and for the set time after
        let g = hub.count("a", &Ask::from("chat"));
        assert_eq!(back(), None);
        drop(g);
        assert_eq!(back(), None);
        let long_ago = || lock(&hub.rt).get_mut("a").into_iter().for_each(|r| (r.last_used, r.mine) = (Some(Instant::now() - Duration::from_secs(301)), None));
        long_ago();
        assert_eq!(back().as_deref(), Some("b"));
        // unloaded by the user: not until a text model is asked for
        hub.park(true);
        assert_eq!(back(), None);
        drop(hub.count("a", &Ask::from("chat")));
        long_ago();
        assert_eq!(back().as_deref(), Some("b"));
        // an app freed it: the set time counts from then
        lock(&hub.away).freed = Some(Instant::now());
        assert_eq!(back(), None);
        lock(&hub.away).freed = None;
        // picked another in the panel: that's use, too
        let mut t = lock(&hub.text).clone();
        t.current = "b".into();
        hub.set_text(t.clone());
        t.current = "a".into();
        hub.set_text(t.clone());
        assert_eq!(back(), None);
        long_ago();
        // something is starting; an app has the GPU for a while; other programs fill the card
        t.busy = true;
        lock(&hub.text).busy = true;
        assert_eq!(back(), None);
        lock(&hub.text).busy = false;
        hub.set_gpu(Some((9.0, 12.0, 0.0)));
        assert_eq!(back(), None);
        hub.set_gpu(Some((1.0, 12.0, 0.0)));
        assert_eq!(back().as_deref(), Some("b"));
        lock(&hub.sessions).insert("s".into(), Session { app: "agent".into(), until: Instant::now() + Duration::from_secs(60), pid: None, started: Instant::now() });
        assert_eq!(back(), None);
        lock(&hub.sessions).clear();
        // it's in, or there's no default
        (lock(&hub.text).current, lock(&hub.text).health) = ("b".into(), Some(Server::Ready));
        assert_eq!(back(), None);
        lock(&hub.settings).policy.clear();
        lock(&hub.text).health = Some(Server::Unloaded);
        assert_eq!(back(), None);
    }

    #[test]
    fn the_default_model_goes_to_standby_or_offline() {
        let (tx, rx) = std::sync::mpsc::channel::<TextCmd>();
        let tx = Mutex::new(tx);
        let mut hub = test_hub(5);
        hub.text_cmd = Box::new(move |c| { let _ = lock(&tx).send(c); });
        let m = |id: &str| TextModel { id: id.into(), label: id.into(), vram: 6.0, ram: 0.0, ram_all: 0.0, large: true, backend: "strata".into(), ctx: 0, aliases: vec![], cost: Default::default() };
        *lock(&hub.text) = TextState { current: "a".into(), health: Some(Server::Ready), models: vec![m("a"), m("b"), m("llama:c")], ..Default::default() };
        lock(&hub.settings).set_default("b");
        let set = |rest: &str| lock(&hub.settings).default_rest = rest.into();
        let state = |id: &str, h: Server| { let mut t = lock(&hub.text); (t.current, t.health) = (id.into(), Some(h)); };
        // asked for a step? (and which)
        let asked = || { hub.bring_back(&hub.units()); match rx.try_recv() { Ok(TextCmd::Rest(id)) => Some(id), Ok(_) => panic!("another command"), Err(_) => None } };
        for rest in ["standby", "offline"] {
            set(rest);
            // another model that's in use, or was a moment ago, stays
            state("a", Server::Ready);
            lock(&hub.rt).entry("a".into()).or_default().last_used = Some(Instant::now());
            assert_eq!(asked(), None);
            lock(&hub.rt).get_mut("a").unwrap().last_used = Some(Instant::now() - Duration::from_secs(301));
            assert_eq!(asked().as_deref(), Some("b"), "{rest}: the other one's time is over");
            state("a", Server::Down);
            assert_eq!(asked().as_deref(), Some("b"), "{rest}: not the one picked yet");
            // picked: on standby its server is up, offline it isn't
            state("b", Server::Down);
            assert_eq!(asked().is_some(), rest == "standby");
            state("b", Server::Unloaded);
            assert_eq!(asked().is_some(), rest == "offline");
            // in use itself
            state("b", Server::Ready);
            assert_eq!(asked(), None);
        }
        // a start that failed isn't tried again and again
        set("standby");
        state("b", Server::Down);
        assert!(asked().is_some());
        lock(&hub.text).failed = "no such file".into();
        assert_eq!(asked(), None);
        assert!(lock(&hub.away).parked);
        hub.park(false);
        lock(&hub.text).failed.clear();
        // one that stays loaded, but whose server unloads it when idle: started again
        set("ready");
        state("b", Server::Unloaded);
        lock(&hub.text).naps = true;
        assert_eq!(asked().as_deref(), Some("b"));
    }

    #[test]
    fn apps_take_turns_and_dont_wait_for_themselves() {
        let hub = with_model(60, true);
        drop(hub.count("a", &Ask::from("chat")));
        // the app that used it may swap it out at once
        assert!(hub.take_turn("b", &Ask::from("chat"), &|| true).is_ok());
        // another app waits, and says for whom; not waiting fails with the reason
        let e = hub.take_turn("b", &Ask { no_wait: true, ..Ask::from("code") }, &|| true).err().unwrap();
        assert_eq!(e, "chat is using the GPU");
        assert!(hub.take_turn("b", &Ask::from("code"), &|| false).is_err(), "it gave up");
        assert!(lock(&hub.queue).is_empty(), "and left the line");
        // the user lets it in from the panel
        let h = hub.clone();
        let t = std::thread::spawn(move || h.take_turn("b", &Ask::from("code"), &|| true).is_ok());
        assert!(wait_for(Duration::from_secs(5), || !hub.waiting().is_empty()));
        let w = hub.waiting().remove(0);
        assert_eq!((w.app.as_str(), w.model.as_str(), w.waits_for.clone()), ("code", "b", vec!["chat".to_string()]));
        hub.let_in(w.n);
        assert!(t.join().unwrap());
    }

    #[test]
    fn a_preview_says_what_goes_and_who_used_it() {
        let hub = with_model(60, true);
        drop(hub.count("a", &Ask::from("chat")));
        let p = hub.preview("b", &Ask::from("code"));
        assert_eq!((p["would_unload"][0]["id"].as_str(), p["would_unload"][0]["last_app"].as_str(), p["waits_for"][0].as_str()), (Some("a"), Some("chat"), Some("chat")));
        assert_eq!(hub.preview("b", &Ask::from("chat"))["waits_for"], json!([]));
        assert_eq!(hub.preview("a", &Ask::from("code"))["would_unload"], json!([]), "already loaded");
    }

    #[test]
    fn a_workflow_says_what_it_takes() {
        let w = workflow_meta("quick", &json!({ "_tray": { "label": "Quick", "vram_gb": 4, "ram_gb": 3 }, "1": {} }));
        assert_eq!((w.label.as_str(), w.est), ("Quick", Some(Est { vram: 4.0, ram: 3.0, large: false })));
        assert!(workflow_meta("big", &json!({ "_tray": { "vram_gb": 11 } })).est.unwrap().large);
        assert!(workflow_meta("plain", &json!({ "1": {} })).est.is_none());
    }

    #[test]
    fn pictures_go_to_a_workflow_that_takes_them() {
        let text = workflow_meta("default", &json!({ "1": {} }));
        let one = workflow_meta("edit", &json!({ "1": { "inputs": { "image": "{{image}}" } } }));
        let two = workflow_meta("two", &json!({ "1": { "inputs": { "image": "{{image}}" } }, "2": { "inputs": { "image": "{{image_2}}" } } }));
        let all = [text, one, two];
        assert_eq!(picture_workflow(&all, "default", 1).as_deref(), Ok("edit"));
        assert_eq!(picture_workflow(&all, "two", 2).as_deref(), Ok("two"));
        assert!(picture_workflow(&all, "edit", 2).unwrap_err().contains("at most 1 picture"));
        assert!(picture_workflow(&all[..1], "default", 1).is_err());
    }

    #[test]
    fn reads_requests_with_length_or_chunks() {
        let raw = b"POST /v1/audio/speech HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhello";
        let r = read_request(&mut BufReader::new(&raw[..])).unwrap();
        assert_eq!((r.method.as_str(), r.path(), r.body.as_slice()), ("POST", "/v1/audio/speech", &b"hello"[..]));
        let raw = b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        let r = read_request(&mut BufReader::new(&raw[..])).unwrap();
        assert_eq!(r.body, b"abcde");
    }

    #[test]
    fn forwarded_heads_are_one_shot_and_keep_auth_and_type() {
        let raw = b"POST /v1/chat/completions?x=1 HTTP/1.1\r\nHost: 127.0.0.1:8090\r\nConnection: keep-alive\r\nAuthorization: Bearer k\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
        let r = read_request(&mut BufReader::new(&raw[..])).unwrap();
        let h = forward_head(&r, 8080, &r.target);
        assert!(h.starts_with("POST /v1/chat/completions?x=1 HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n"));
        assert!(h.contains("Authorization: Bearer k\r\n") && h.contains("Content-Type: application/json\r\n"));
        assert!(h.contains("Connection: close\r\n") && h.contains("Content-Length: 2\r\n") && !h.contains("keep-alive"));
    }

    #[test]
    fn websocket_upgrades_keep_their_connection_headers() {
        let raw = b"GET /comfy/ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n";
        let r = read_request(&mut BufReader::new(&raw[..])).unwrap();
        let h = forward_head(&r, 8188, "/ws");
        assert!(h.contains("Connection: Upgrade\r\n") && h.contains("Upgrade: websocket\r\n") && !h.contains("Connection: close"));
    }

    #[test]
    fn templates_fill_typed_values_text_and_defaults() {
        let mut wf = json!({"3": {"inputs": {"seed": "{{seed}}", "steps": "{{steps:20}}", "text": "photo of {{prompt}}", "width": "{{width}}"}}});
        let mut vars: HashMap<&str, Value> = HashMap::new();
        vars.insert("seed", json!(42));
        vars.insert("prompt", json!("a cat"));
        vars.insert("width", json!(1024));
        fill(&mut wf, &vars);
        fill_defaults(&mut wf);
        assert_eq!(wf, json!({"3": {"inputs": {"seed": 42, "steps": 20, "text": "photo of a cat", "width": 1024}}}));
    }

    #[test]
    fn png_text_chunks_are_dropped() {
        let chunk = |kind: &[u8], data: &[u8]| {
            let mut c = (data.len() as u32).to_be_bytes().to_vec();
            c.extend_from_slice(kind);
            c.extend_from_slice(data);
            c.extend_from_slice(&[0, 0, 0, 0]);
            c
        };
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(chunk(b"IHDR", &[1; 13]));
        png.extend(chunk(b"tEXt", b"prompt\0secret"));
        png.extend(chunk(b"IDAT", &[2; 5]));
        png.extend(chunk(b"IEND", &[]));
        let out = strip_png_text(&png);
        assert!(!out.windows(6).any(|w| w == b"secret"));
        assert_eq!(out.len(), png.len() - (12 + 13));
    }

    #[test]
    fn an_app_that_left_is_noticed() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let app = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (srv, _) = l.accept().unwrap();
        assert!(!client_gone(&srv), "still connected");
        drop(app);
        std::thread::sleep(Duration::from_millis(100));
        assert!(client_gone(&srv), "closed");
    }

    #[test]
    fn query_parameters_are_decoded() {
        assert_eq!(query("/x/info?model=llama%3Agpt-oss-20b&x=1", "model").as_deref(), Some("llama:gpt-oss-20b"));
        assert_eq!(query("/x/info?model=Qwen4+35B", "model").as_deref(), Some("Qwen4 35B"));
        assert_eq!(query("/x/info", "model"), None);
        assert_eq!(template_default("false"), json!(false));
        assert_eq!(template_default("0.7"), json!(0.7));
    }

    #[test]
    fn base64_round_trips() {
        for s in [&b""[..], b"f", b"fo", b"foo", b"foobar", &[0u8, 255, 10, 200]] {
            assert_eq!(unbase64(&base64(s)), s);
        }
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn binary_answers_are_dechunked() {
        assert_eq!(dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"), b"abcde");
    }
}
