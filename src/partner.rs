//! Multi-device sharing (Settings › Multi-device, experimental, off by default): another PC with QwkTray takes requests this one would
//! have to wait for, and the other way round. A model is never split: each request runs whole, on one of them.
//!
//! - Pairing: one PC shows a code, the other one is told the code and the address. Both then keep a secret of their own
//!   (link.rs), and each other's addresses. One partner at a time.
//! - They reach each other over the local network, Tailscale or both.
//! - Every few seconds each asks the other what it has, what's loaded and whether it's free.
//! - A request for a model both have goes to the PC that should be done first (`seconds`). A model only the other PC
//!   has is listed too. When the other PC says no, the request runs here as always.
//! - A server lends its card. With "this PC first" only when nothing on it needs the card: no app or user in the last
//!   minutes, nobody waiting, no full-screen program, no other program filling the card. Else the other PC's requests
//!   take turns with those of the apps on it. Its owner can pause that at once, which frees the card.
//! - A server can use the other PC too (`two_use`): when that's sooner, when it's busy itself, or whenever it can. With
//!   `two_keep` a picture or speech also goes there when making it here would unload a model.
//! - A client runs nothing itself: every request goes to the other PC and waits there for its turn, and no model is
//!   loaded here by itself. When the other PC can't be reached, or hasn't got the model, the app is told so. (Loading a
//!   model by hand, in the tray, still works.)
//!
//! Requests pass through memory only, as everywhere in the gateway. The other PC learns this PC's name and the request,
//! not which app it's from. A request that came from the other PC is never sent back to it.

use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::sync::atomic::AtomicUsize;

use serde::{Deserialize, Serialize};

use super::*;
use crate::link::{self, For, Reader, Secret, Writer};

/// The usual port for the other PC to reach this one.
pub const PORT: u16 = 8097;
/// How a request from the other PC is named here: "Laptop (other PC)".
const GUEST: &str = " (other PC)";
/// Marks a request the link passes on to the gateway; its value is only known in here.
const TOKEN: &str = "x-qwk-link";
/// A PC is free when nobody there used a model for this long (`two_quiet_min`, as it is at first).
#[cfg(test)]
const FREE_AFTER: Duration = Duration::from_secs(60);
const ASK_EVERY: Duration = Duration::from_secs(5);
/// What the other PC said counts this long.
const FRESH: Duration = Duration::from_secs(20);
const CODE_FOR: Duration = Duration::from_secs(600);
/// wrong codes until the code is thrown away
const TRIES: u32 = 10;
/// connections at once
const MOST: usize = 24;
/// how long a client's request waits for the other PC to be free
const WAITS: Duration = Duration::from_secs(600);

/// What the other PC may ask of this one's models.
const WORK: [&str; 8] = ["/v1/chat/completions", "/v1/completions", "/v1/responses", "/v1/embeddings", "/v1/messages",
                         "/v1/audio/speech", "/v1/audio/transcriptions", "/v1/images/generations"];

/// The paired PC, as it's kept in two-pcs.json (the secret encrypted for this Windows user).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Kept {
    name: String,
    /// "192.168.1.20:8097", "laptop.example.ts.net:8097"
    addrs: Vec<String>,
    secret: String,
}

#[derive(Clone)]
struct Peer {
    name: String,
    addrs: Vec<String>,
    secret: Secret,
}

/// A model on the other PC.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Theirs {
    id: String,
    name: String,
    /// text | voice | hearing | image
    kind: String,
    backend: String,
    /// the same on both PCs: the same model
    key: String,
    ctx: u32,
    vision: bool,
    audio: bool,
    loaded: bool,
    busy: bool,
    /// it would run for this PC now; else why not
    can: bool,
    why: String,
    vram: f64,
    ram: f64,
    large: bool,
    side: Side,
    voices: Vec<String>,
    /// what GET /x/info says there
    info: Value,
}

/// What `seconds` needs to know about one PC and one model.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Side {
    pub loaded: bool,
    /// answering something already
    pub busy: bool,
    /// another app has the GPU: how long it may take until it's this one's turn
    pub wait_s: f64,
    /// loading it takes about this long
    pub load_s: f64,
    /// models that would have to go first
    pub evicts: usize,
    /// a usual answer takes about this long
    pub work_s: f64,
}

/// What the other PC said last.
#[derive(Clone, Default)]
struct There {
    at: Option<SocketAddr>,
    seen: Option<Instant>,
    rtt: Duration,
    free: bool,
    /// its own mode (None: an older version, which doesn't say)
    lends: Option<bool>,
    uses: Option<bool>,
    why: String,
    gpu: String,
    vram: f64,
    models: Vec<Theirs>,
    /// how many of those are here too, and how many aren't
    shared: usize,
    more: usize,
    error: String,
}

struct Invite {
    code: String,
    until: Instant,
    tries: u32,
}

struct Door {
    at: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Drop for Door {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A request from the other PC, running here.
struct Guest {
    n: u64,
    id: String,
    model: String,
    socks: Vec<TcpStream>,
}

/// A request of ours on the other PC.
#[derive(Clone)]
struct Out {
    n: u64,
    id: String,
    label: String,
    app: String,
}

#[derive(Default)]
pub struct Two {
    /// where the pairing is kept
    file: Mutex<Option<PathBuf>>,
    peer: Mutex<Option<Peer>>,
    there: Mutex<There>,
    invite: Mutex<Option<Invite>>,
    doors: Mutex<Vec<Door>>,
    door_error: Mutex<String>,
    guests: Mutex<Vec<Guest>>,
    out: Mutex<Vec<Out>>,
    /// where an app's last request for a model went (true: the other PC), so a chat stays where its text was read already
    last: Mutex<HashMap<(String, String), (bool, Instant)>>,
    /// models loading for the other PC
    pub(super) loading: AtomicUsize,
    running: AtomicBool,
    open: Arc<AtomicUsize>,
    token: OnceLock<String>,
    /// this PC, to notice when it's paired with itself
    me: OnceLock<String>,
    names: Mutex<Vec<String>>,
}

/// For Settings and the panel.
#[derive(Clone, Default, Debug)]
pub struct View {
    pub paired: bool,
    pub name: String,
    pub reachable: bool,
    pub free: bool,
    pub line: String,
    pub detail: String,
    pub error: String,
    pub code: String,
    pub code_mins: u64,
    pub addrs: Vec<String>,
    /// the other PC uses this PC's models now: which
    pub guest: String,
    /// what of ours runs there
    pub out: String,
    /// models both have, and ones only there
    pub shared: usize,
    pub more: usize,
}

pub fn is_guest(app: &str) -> bool {
    app.ends_with(GUEST)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn pc_name() -> String {
    let n = turns::clean_name(&std::env::var("COMPUTERNAME").unwrap_or_default());
    if n.is_empty() { "PC".into() } else { n }
}

/// Tailscale's own addresses (100.64.0.0/10, fd7a:115c:a1e0::/48).
fn over_tailscale(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.octets()[0] == 100 && (64..128).contains(&v.octets()[1]),
        IpAddr::V6(v) => v.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// "192.168.1.20", "laptop:8097", "http://laptop:8097/" → "host:port". None when it can't be an address.
fn read_address(typed: &str) -> Option<String> {
    let t = typed.trim().trim_start_matches("http://").trim_end_matches('/');
    if t.is_empty() || t.len() > 200 || !t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'[' | b']')) {
        return None;
    }
    if t.parse::<std::net::Ipv6Addr>().is_ok() {
        return Some(format!("[{t}]:{PORT}"));
    }
    match t.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !t.ends_with(']') => p.parse::<u16>().ok().filter(|p| *p != 0).map(|p| format!("{h}:{p}")),
        _ => Some(format!("{t}:{PORT}")),
    }
}

/// Seconds until an answer would be done on that PC. `other`: the app's last request for this model went to the other
/// one, so this one has to read the whole conversation again. `net`: what sending it over takes.
fn seconds(s: &Side, other: bool, net: f64) -> f64 {
    let wait = s.wait_s + if s.busy { s.work_s } else { 0.0 };
    let load = if s.loaded { 0.0 } else { s.load_s + 4.0 * s.evicts as f64 };
    wait + load + s.work_s + net + if other { 4.0 } else { 0.0 }
}

/// Is the other PC worth it? Only when it's clearly sooner: this PC is the usual place.
fn better(here: f64, there: f64) -> bool {
    there + (here * 0.15).max(1.5) < here
}

// ---- on the PC that lends -------------------------------------------------------------------------------------------

impl Hub {
    /// The module is on (it needs the gateway).
    fn two_on(&self) -> bool {
        let s = lock(&self.settings);
        s.ext("two") && s.ext("gateway") && !self.stop.load(Ordering::Relaxed)
    }

    /// The other PC's requests take their turn like any app's here.
    fn serves(&self) -> bool {
        let s = lock(&self.settings);
        s.two_lend && s.two_turns()
    }

    /// Set to Client, with a PC to use: nothing runs here by itself.
    pub fn client(&self) -> bool {
        let only = {
            let s = lock(&self.settings);
            s.two_use && !s.two_lend
        };
        only && self.two_on() && lock(&self.two.peer).is_some()
    }

    /// Someone here is at work with the models, or with the whole PC: the card isn't free.
    fn at_work(&self) -> Result<(), String> {
        let no = |s: &str| Err(s.to_string());
        let (lend, paused, quiet) = {
            let s = lock(&self.settings);
            (s.two_lend, s.two_paused, Duration::from_secs(s.two_quiet_min.max(1) as u64 * 60))
        };
        if !lend {
            return no("it isn't lending its card");
        }
        if paused {
            return no("sharing is paused there");
        }
        if self.serves() {
            return Ok(());
        }
        let for_guest = self.two.loading.load(Ordering::Relaxed) > 0;
        if !for_guest && (lock(&self.text).busy || !lock(&self.loading).is_empty()) {
            return no("a model is starting or stopping there");
        }
        if !lock(&self.sessions).is_empty() {
            return no("an app there is working");
        }
        if lock(&self.queue).iter().any(|t| !is_guest(&t.app)) {
            return no("an app there is waiting for the card");
        }
        let cpu: Vec<String> = self.services().into_iter().filter(|s| s.on_cpu()).map(|s| s.id).collect();
        // an app that asks the text model's own server directly
        let text = lock(&self.text).clone();
        let counted = lock(&self.rt).get(&text.current).is_some_and(|r| r.inflight > 0);
        let direct = text.health == Some(Server::Ready) && !counted && self.busy(&text.current);
        let mut rt = lock(&self.rt);
        if direct {
            rt.entry(text.current).or_default().mine = Some(Instant::now());
        }
        let used = rt.iter().filter(|(id, _)| !cpu.contains(id)).any(|(_, r)| {
            r.mine.is_some_and(|t| t.elapsed() < quiet) || r.by.iter().any(|(a, u)| u.inflight > 0 && !is_guest(a))
        });
        drop(rt);
        if used {
            return no("its models are in use there");
        }
        if crate::win::full_screen() {
            return no("a full-screen program is running there");
        }
        Ok(())
    }

    /// `at_work` aside: could this model come in without taking anything the user wants to stay?
    fn makes_room(&self, units: &[Unit], id: &str, est: Option<Est>) -> Result<usize, String> {
        let Some(u) = units.iter().find(|u| u.id == id) else { return Err("it isn't there any more".into()) };
        if u.policy == Policy::Manual {
            return Err("it's set to load only by hand there".into());
        }
        if u.cpu {
            return Ok(0);
        }
        let ask = Ask { est, by_request: true, ..Default::default() };
        let victims = self.plan(units.to_vec(), id, &ask).map_err(|_| "it doesn't fit there now".to_string())?;
        if !self.serves() && units.iter().any(|v| (v.policy == Policy::Keep || lock(&self.settings).stays(&v.id)) && victims.contains(&v.id)) {
            return Err("another model is kept loaded there".into());
        }
        if u.loaded && victims.is_empty() {
            return Ok(0);
        }
        // what other programs have on the card (a desktop with a browser takes 1–2 GB, and the plan leaves room for that)
        if let Some((used, total, _)) = *lock(&self.gpu_now) {
            let ours: f64 = units.iter().filter(|u| u.loaded && !u.cpu).map(|u| u.vram).sum();
            let others = used - ours;
            if others > 2.5 && others + est.map(|e| e.vram).unwrap_or(u.vram) > total {
                return Err("another program there is using the card".into());
            }
        }
        Ok(victims.len())
    }

    /// The same on both PCs: the same model. (For ComfyUI: per workflow, see `status`.)
    fn key_of(&self, id: &str) -> Option<String> {
        if let Some(t) = lock(&self.text).models.iter().find(|m| m.id == id).cloned() {
            if t.backend != "llama" {
                return Some(format!("{}|{}", t.backend, t.aliases.first().unwrap_or(&t.id).to_ascii_lowercase()));
            }
            let name = t.id.strip_prefix(crate::config::LLAMA_PREFIX).unwrap_or(&t.id);
            let gguf = lock(&self.settings).llama_models.iter().find(|m| m.name == name)?.gguf.clone();
            return Some(format!("gguf|{}|{}", gguf.file_name()?.to_string_lossy().to_ascii_lowercase(), crate::files::len(&gguf)?));
        }
        let s = self.service(id)?;
        Some(format!("{}|{}", s.backend, s.id.to_ascii_lowercase()))
    }

    /// How this PC would do with that model now, for an app here (`app`) or the other PC.
    fn side(&self, units: &[Unit], id: &str, app: &str, est: Option<Est>) -> Result<Side, String> {
        let Some(u) = units.iter().find(|u| u.id == id) else { return Err("no such model".into()) };
        let ask = Ask { est, ..Ask::from(app) };
        let victims = self.plan(units.to_vec(), id, &ask)?;
        let waits = !self.blockers(&victims, app, Duration::ZERO).is_empty();
        let rules = self.rules();
        let (tested, took) = {
            let s = lock(&self.settings);
            (s.speed_tests.get(id).map(|t| t.tok_s).filter(|v| *v > 0.5), s.load_secs.get(&format!("loading|{id}")).map(|v| *v as f64).filter(|v| *v > 0.5))
        };
        let last = lock(&self.rt).get(id).and_then(|r| r.last_ms).map(|ms| (ms as f64 / 1000.0).clamp(0.5, 120.0));
        let work_s = if self.is_text(id) {
            // about 400 words' worth; half in RAM is several times slower than all on the card
            400.0 / tested.unwrap_or(if u.ram < 3.0 { 35.0 } else { 12.0 })
        } else {
            last.unwrap_or(if self.service(id).is_some_and(|s| s.kind == "image") { 20.0 } else { 4.0 })
        };
        let loaded = u.loaded && victims.is_empty();
        Ok(Side {
            loaded,
            busy: lock(&self.rt).get(id).is_some_and(|r| r.inflight > 0),
            wait_s: if !waits { 0.0 } else if rules.one_app { 300.0 } else { rules.turn().as_secs_f64() },
            load_s: took.unwrap_or(3.0 + u.vram + u.ram), // about a GB a second
            evicts: victims.len(),
            work_s,
        })
    }

    /// What this PC tells the other one about itself.
    fn status(&self) -> Value {
        let free = self.at_work();
        let units = self.units_from(true);
        let text = lock(&self.text).clone();
        let mut models: Vec<Theirs> = vec![];
        let shared = lock(&self.settings).clone();
        for u in units.iter().filter(|u| shared.two_shares(&u.id)) {
            let Some(key) = self.key_of(&u.id) else { continue };
            let room = free.clone().and_then(|_| self.makes_room(&units, &u.id, None));
            let name = lock(&self.settings).model_label(&u.id); // (on its own: `side` needs the settings too)
            let side = self.side(&units, &u.id, &guest_name(&self.two.peer_name()), None).unwrap_or_default();
            let mut m = Theirs {
                id: u.id.clone(),
                name,
                key,
                loaded: u.loaded,
                can: room.is_ok(),
                why: room.err().unwrap_or_default(),
                vram: round1(u.vram),
                ram: round1(u.ram),
                large: u.large,
                side,
                ..Default::default()
            };
            m.busy = m.side.busy;
            if let Some(t) = text.models.iter().find(|t| t.id == u.id) {
                (m.kind, m.backend, m.ctx) = ("text".into(), t.backend.clone(), t.ctx);
                m.info = self.info(&t.id).unwrap_or(Value::Null);
                (m.vision, m.audio) = (m.info["vision"] == true, m.info["audio"] == true);
                models.push(m);
            } else if let Some(s) = self.service(&u.id) {
                (m.kind, m.backend) = (s.kind.clone(), s.backend.clone());
                match s.backend.as_str() {
                    // what counts there is the workflow
                    "comfy" => {
                        for (name, key, est) in self.workflow_keys() {
                            let room = free.clone().and_then(|_| self.makes_room(&units, &u.id, est));
                            models.push(Theirs {
                                id: format!("{}:{name}", s.id), key, can: room.is_ok(), why: room.err().unwrap_or_default(),
                                side: self.side(&units, &s.id, "", est).unwrap_or_default(), ..m.clone()
                            });
                        }
                    }
                    image_apps::SWARM | image_apps::OPENAI => {
                        let all = lock(&self.app_models).get(&s.id).map(|(_, m)| m.clone()).unwrap_or_default();
                        models.extend(all.into_iter().map(|n| Theirs { id: format!("{}:{n}", s.id), key: format!("{}|{}", s.backend, n.to_ascii_lowercase()), name: n, ..m.clone() }));
                    }
                    _ => {
                        m.voices = services::voices(&s).into_iter().map(|v| v.0).collect();
                        models.push(m);
                    }
                }
            }
        }
        let (gpu, vram) = gpu();
        let (lends, uses) = {
            let s = lock(&self.settings);
            (s.two_lend, s.two_use)
        };
        json!({ "ok": true, "v": 1, "lends": lends, "uses": uses, "free": free.is_ok(), "why": free.err().unwrap_or_default(), "gpu": gpu, "vram": vram,
                "addrs": *lock(&self.two.names), "models": models })
    }

    /// Each image workflow with what it takes, and a fingerprint of its file: "quick" may be something else over there.
    fn workflow_keys(&self) -> Vec<(String, String, Option<Est>)> {
        let dir = lock(&self.settings).comfy_workflows.clone();
        workflows(&dir)
            .into_iter()
            .filter_map(|w| {
                let v: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(format!("{}.json", w.name))).ok()?).ok()?;
                let mut h = crate::net::Sha256::new();
                h.add(v.to_string().as_bytes());
                Some((w.name, format!("comfy|{}", h.hex()), w.est))
            })
            .collect()
    }

    /// Stop what the other PC is running here, now.
    pub fn take_back(&self) {
        let g = std::mem::take(&mut *lock(&self.two.guests));
        if !g.is_empty() {
            crate::log(&format!("multi-device sharing: the card was taken back ({} stopped)", g.len()));
        }
        for s in g.iter().flat_map(|g| &g.socks) {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Which models are shared was changed: what the other PC runs here with one that isn't any more stops.
    pub fn drop_unshared(&self) {
        let s = lock(&self.settings).clone();
        let mut g = lock(&self.two.guests);
        for x in g.iter().filter(|x| !s.two_shares(&x.id)) {
            for k in &x.socks {
                let _ = k.shutdown(Shutdown::Both);
            }
        }
        g.retain(|x| s.two_shares(&x.id));
    }

    /// This PC's owner wants the card: stop what the other PC is running, and unload what's only loaded for it. (A model
    /// someone here used since, the default model and one that's kept loaded stay.)
    pub fn free_from_guest(self: &Arc<Self>) {
        self.take_back();
        let units = self.units_from(true);
        let theirs: Vec<String> = {
            let settings = lock(&self.settings).clone();
            let rt = lock(&self.rt);
            units
                .iter()
                .filter(|u| u.loaded && !u.cpu && u.policy != Policy::Keep && !settings.stays(&u.id))
                .filter(|u| {
                    rt.get(&u.id).is_some_and(|r| {
                        let guest = r.by.iter().filter(|(a, _)| is_guest(a)).filter_map(|(_, u)| u.last).max();
                        guest.is_some() && guest > r.mine
                    })
                })
                .map(|u| u.id.clone())
                .collect()
        };
        for id in theirs {
            let h = self.clone();
            std::thread::spawn(move || {
                let _gpu = lock(&h.gpu);
                crate::log(&match h.unload_now(&id) {
                    Ok(()) => format!("multi-device sharing: {id} was only loaded for the other PC, so it's unloaded"),
                    Err(e) => format!("multi-device sharing: {e}"),
                });
            });
        }
    }

    /// Is this request one the link passed on? Then the app's name may say so.
    pub(super) fn from_link(&self, req: &Request) -> bool {
        req.header(TOKEN).is_some_and(|t| t == self.two.token())
    }
}

/// The graphics card's name and memory (read once).
fn gpu() -> (String, f64) {
    static GPU: OnceLock<(String, f64)> = OnceLock::new();
    GPU.get_or_init(|| crate::sys::gpu_info().map(|g| (g.0, round1(g.1))).unwrap_or_default()).clone()
}

fn guest_name(pc: &str) -> String {
    format!("{}{GUEST}", if pc.is_empty() { "The" } else { pc })
}

/// An app may not call itself what the other PC is called.
pub(super) fn plain_name(n: String) -> String {
    n.strip_suffix(GUEST).map(str::to_string).unwrap_or(n)
}

impl Two {
    fn token(&self) -> &str {
        self.token.get_or_init(|| hex(&link::random::<16>()))
    }
    fn me(&self) -> &str {
        self.me.get_or_init(|| hex(&link::random::<16>()))
    }
    fn peer_name(&self) -> String {
        lock(&self.peer).as_ref().map(|p| p.name.clone()).unwrap_or_default()
    }

    fn load(&self, file: PathBuf) {
        let kept: Option<Kept> = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok());
        *lock(&self.file) = Some(file);
        if let Some(k) = kept {
            match link::unseal(&unbase64(&k.secret)).and_then(|s| Secret::try_from(s).ok()) {
                Some(secret) => *lock(&self.peer) = Some(Peer { name: k.name, addrs: k.addrs, secret }),
                None => crate::log("multi-device sharing: the pairing can't be read by this user: pair again"),
            }
        }
    }

    fn set_peer(&self, p: Option<Peer>) -> Result<(), String> {
        if let Some(file) = lock(&self.file).clone() {
            match &p {
                Some(p) => {
                    let kept = Kept { name: p.name.clone(), addrs: p.addrs.clone(), secret: base64(&link::seal(&p.secret).ok_or("the pairing couldn't be encrypted")?) };
                    let tmp = file.with_extension("tmp");
                    std::fs::write(&tmp, serde_json::to_string_pretty(&kept).unwrap_or_default()).and_then(|_| std::fs::rename(&tmp, &file)).map_err(|e| format!("couldn't save the pairing: {e}"))?;
                }
                None => {
                    if let Err(e) = std::fs::remove_file(&file) {
                        if e.kind() != io::ErrorKind::NotFound {
                            return Err(format!("couldn't remove the pairing: {e}"));
                        }
                    }
                }
            }
        }
        *lock(&self.peer) = p;
        *lock(&self.there) = There::default();
        lock(&self.last).clear();
        Ok(())
    }

    fn code_secret(&self) -> Option<Secret> {
        let i = lock(&self.invite);
        i.as_ref().filter(|i| i.until > Instant::now()).and_then(|i| link::code_secret(&i.code))
    }
}

/// Names from the other PC, as they may be shown and kept.
fn told_name(v: &Value) -> String {
    let n = plain_name(turns::clean_name(v["name"].as_str().unwrap_or("")));
    if n.is_empty() { "Other PC".into() } else { n }
}

fn told_addrs(v: &Value) -> Vec<String> {
    v["addrs"].as_array().into_iter().flatten().filter_map(|a| read_address(a.as_str()?)).take(4).collect()
}

/// One connection from outside.
fn serve(hub: &Arc<Hub>, s: TcpStream) {
    let mut pairing = false;
    let r = link::accept(s, |what| match what {
        For::Pairing => {
            pairing = true;
            hub.two.code_secret()
        }
        For::Work => lock(&hub.two.peer).as_ref().map(|p| p.secret),
    });
    match r {
        Ok((For::Pairing, r, w)) => {
            if let Err(e) = invited(hub, r, w) {
                crate::log(&format!("multi-device sharing: pairing didn't work: {e}"));
            }
        }
        Ok((For::Work, mut r, mut w)) => {
            let Ok(v) = r.json(64 << 10) else { return };
            match v["do"].as_str() {
                Some("status") => {
                    let _ = w.json(&hub.status()).and_then(|_| w.finish());
                }
                Some("unpair") => {
                    crate::log(&format!("multi-device sharing: {} ended the pairing", hub.two.peer_name()));
                    hub.take_back();
                    let _ = hub.two.set_peer(None);
                }
                Some("run") => run_for(hub, &v, r, w),
                _ => {}
            }
        }
        Err(e) if pairing && e.kind() == io::ErrorKind::PermissionDenied => {
            let mut i = lock(&hub.two.invite);
            if let Some(x) = i.as_mut() {
                x.tries += 1;
                if x.tries >= TRIES {
                    crate::log("multi-device sharing: too many wrong codes, the code is off");
                    *i = None;
                }
            }
        }
        Err(_) => {}
    }
}

/// The other PC knows the code: make the secret both keep from now on.
fn invited(hub: &Arc<Hub>, mut r: Reader, mut w: Writer) -> Result<(), String> {
    let e = |e: io::Error| e.to_string();
    let v = r.json(8 << 10).map_err(e)?;
    if v["me"].as_str() == Some(hub.two.me()) {
        let _ = w.json(&json!({ "error": "that's this PC itself" }));
        return Err("it's this PC itself".into());
    }
    let secret: Secret = link::random();
    w.json(&json!({ "ok": true, "name": pc_name(), "addrs": *lock(&hub.two.names), "secret": base64(&secret) })).map_err(e)?;
    r.patience(Some(Duration::from_secs(10)));
    if r.json(1 << 10).map_err(e)?["ok"] != true {
        return Err("the other PC gave up".into());
    }
    *lock(&hub.two.invite) = None; // used
    let p = Peer { name: told_name(&v), addrs: told_addrs(&v), secret };
    crate::log(&format!("multi-device sharing: paired with {}", p.name));
    hub.two.set_peer(Some(p))
}

/// A request from the other PC: see that this PC is free, load the model, then let the gateway answer it.
fn run_for(hub: &Arc<Hub>, v: &Value, r: Reader, mut w: Writer) {
    let (name, path) = (v["model"].as_str().unwrap_or(""), v["path"].as_str().unwrap_or(""));
    // `later`: asking again may help
    let mut no = |why: &str, later: bool| {
        let _ = w.json(&json!({ "ok": false, "why": why, "later": later })).and_then(|_| w.finish());
    };
    let mut refuse = |why: &str| no(why, false);
    let port = hub.port();
    if !hub.two_on() || port == 0 || !WORK.contains(&path) {
        return refuse("it isn't lending its card now");
    }
    // "comfyui:quick": the app and its workflow
    let (base, part) = name.split_once(':').filter(|(b, _)| hub.service(b).is_some()).map(|(b, p)| (b, Some(p))).unwrap_or((name, None));
    let Some(id) = hub.resolve_known(base) else { return refuse("it doesn't have that model any more") };
    if !lock(&hub.settings).two_shares(&id) {
        return refuse("it doesn't share that model");
    }
    let est = part.and_then(|p| hub.workflow_est(&id, Some(p)));
    if let Err(why) = hub.at_work() {
        let later = lock(&hub.settings).lends();
        return no(&why, later);
    }
    if let Err(why) = hub.makes_room(&hub.units_from(true), &id, est) {
        return no(&why, why.starts_with("another program"));
    }
    let Ok(sock) = crate::sys::clone_private(r.socket()) else { return };
    let n = hub.tickets.fetch_add(1, Ordering::Relaxed);
    lock(&hub.two.guests).push(Guest { n, id: id.clone(), model: name.into(), socks: vec![sock] });
    let _gone = Leave { hub, n };
    let app = guest_name(&hub.two.peer_name());
    // here until the answer is through: the model stays. (Not for pictures: the gateway weighs their workflow itself.)
    let ask = Ask { no_wait: !hub.serves(), ..Ask::from(&app) };
    let picture = path == "/v1/images/generations";
    let _guard = if picture {
        None
    } else {
        let gone = || client_gone(r.socket()) || !lock(&hub.settings).lends() || !lock(&hub.settings).two_shares(&id);
        hub.two.loading.fetch_add(1, Ordering::Relaxed);
        let g = hub.acquire(&id, &ask, &|| !gone());
        hub.two.loading.fetch_sub(1, Ordering::Relaxed);
        match g {
            Ok(mut g) => {
                g.timed = false;
                Some(g)
            }
            Err(e) => {
                crate::log(&format!("multi-device sharing: {id} for {app}: {e}"));
                return refuse("it couldn't load the model now");
            }
        }
    };
    if w.json(&json!({ "ok": true })).is_err() {
        return;
    }
    r.patience(Some(Duration::from_secs(120)));
    let mut r = BufReader::new(r);
    let Ok(req) = read_request_with(&mut r, || ()) else { return };
    let mut r = r.into_inner();
    r.patience(None);
    // only what was agreed on, and nothing else of the request's head
    let same = req.model().is_some_and(|m| m == name);
    if req.method != "POST" || req.path() != path || !same {
        crate::log("multi-device sharing: refused a request for something else than agreed");
        let _ = w.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").and_then(|_| w.finish());
        return;
    }
    let mut headers: Vec<(String, String)> = req.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-type") || k.eq_ignore_ascii_case("accept")).cloned().collect();
    headers.push(("X-App".into(), app));
    headers.push((TOKEN.into(), hub.two.token().into()));
    let req = Request { method: req.method, target: path.into(), headers, body: req.body };
    let Ok(mut s) = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(5)) else { return };
    crate::sys::keep_private(&s);
    let _ = s.set_nodelay(true);
    let (Ok(stop), Ok(mine)) = (crate::sys::clone_private(&s), crate::sys::clone_private(&s)) else { return };
    if let Some(g) = lock(&hub.two.guests).iter_mut().find(|g| g.n == n) {
        g.socks.push(mine);
    }
    if s.write_all(forward_head(&req, port, path).as_bytes()).and_then(|_| s.write_all(&req.body)).is_err() {
        return;
    }
    // the other PC sends nothing more until it's done, or gone: then the model needn't go on
    let ended = Arc::new(AtomicBool::new(false));
    let e2 = ended.clone();
    let watch = std::thread::spawn(move || {
        let _ = r.read(&mut [0u8; 1]);
        if !e2.load(Ordering::Relaxed) {
            let _ = stop.shutdown(Shutdown::Both);
        }
    });
    let mut buf = vec![0u8; 32 << 10];
    let ok = loop {
        match s.read(&mut buf) {
            Ok(0) => break true,
            Ok(n) => {
                if w.write_all(&buf[..n]).is_err() {
                    break false;
                }
            }
            Err(_) => break false,
        }
    };
    ended.store(true, Ordering::Relaxed);
    // taken back: no proper end, so the other PC doesn't take half an answer for a whole one
    let kept = lock(&hub.two.guests).iter().any(|g| g.n == n);
    if !(ok && kept && w.finish().is_ok()) {
        w.close();
    }
    let _ = watch.join();
}

/// Takes a guest off the list when its request is over.
struct Leave<'a> {
    hub: &'a Hub,
    n: u64,
}

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        lock(&self.hub.two.guests).retain(|g| g.n != self.n);
    }
}

fn open_door(hub: &Arc<Hub>, at: SocketAddr) -> io::Result<Door> {
    let l = TcpListener::bind(at)?;
    crate::sys::keep_private(&l);
    l.set_nonblocking(true)?;
    let at = l.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let (h, flag) = (hub.clone(), stop.clone());
    std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            match l.accept() {
                Ok((s, from)) => {
                    let near = match from.ip() {
                        IpAddr::V4(v) => crate::share::is_private(v) || v.is_loopback() || over_tailscale(v.into()),
                        IpAddr::V6(v) => v.is_loopback() || over_tailscale(v.into()),
                    };
                    if !near || h.two.open.load(Ordering::Relaxed) >= MOST {
                        continue;
                    }
                    h.two.open.fetch_add(1, Ordering::Relaxed);
                    let h = h.clone();
                    std::thread::spawn(move || {
                        serve(&h, s);
                        h.two.open.fetch_sub(1, Ordering::Relaxed);
                    });
                }
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    });
    Ok(Door { at, stop })
}

// ---- on the PC that asks --------------------------------------------------------------------------------------------

/// Which ways to the other PC are on.
#[derive(Clone, Copy)]
struct Ways {
    lan: bool,
    tailnet: bool,
}

impl Ways {
    const ALL: Ways = Ways { lan: true, tailnet: true };
    fn of(hub: &Hub) -> Ways {
        let s = lock(&hub.settings);
        Ways { lan: s.two_lan, tailnet: s.two_tailnet }
    }
    fn may(&self, ip: IpAddr) -> bool {
        ip.is_loopback() || if over_tailscale(ip) { self.tailnet } else { self.lan }
    }
}

/// Talk to the other PC: its nearest address that answers.
fn reach(p: &Peer, first: Option<SocketAddr>, ways: Ways) -> Result<(SocketAddr, Reader, Writer), String> {
    let mut all: Vec<SocketAddr> = first.into_iter().collect();
    for a in &p.addrs {
        all.extend(a.to_socket_addrs().into_iter().flatten().filter(|a| !all.contains(a)).take(2).collect::<Vec<_>>());
    }
    all.retain(|a| ways.may(a.ip()));
    if all.is_empty() && !(ways.lan && ways.tailnet) {
        return Err(if ways.lan { "it isn't on this network, and Tailscale is off here" } else if ways.tailnet { "it isn't on Tailscale, and the local network is off here" } else { "the local network and Tailscale are both off here" }.into());
    }
    let mut why = String::from("it doesn't answer: is it on, with multi-device sharing turned on there too?");
    for at in all {
        let wait = Duration::from_millis(if over_tailscale(at.ip()) { 4000 } else { 1200 });
        match link::connect(at, For::Work, &p.secret, wait) {
            Ok((r, w)) => return Ok((at, r, w)),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => why = "it doesn't know this PC any more: pair them again".into(),
            Err(_) => {}
        }
    }
    Err(why)
}

fn ask_status(hub: &Arc<Hub>, nearest: bool) {
    let Some(p) = lock(&hub.two.peer).clone() else { return };
    let known = lock(&hub.two.there).at.filter(|_| !nearest);
    let r = reach(&p, known, Ways::of(hub)).and_then(|(at, mut r, mut w)| {
        // a round trip on the open connection
        r.patience(Some(Duration::from_secs(15)));
        let ask = Instant::now();
        w.json(&json!({ "do": "status" })).map_err(|e| e.to_string())?;
        let v = r.json(4 << 20).map_err(|_| "it broke off".to_string())?;
        Ok((at, ask.elapsed(), v))
    });
    if lock(&hub.two.peer).as_ref().is_none_or(|now| now.secret != p.secret) {
        return; // unpaired meanwhile
    }
    match r {
        Ok((at, rtt, v)) => {
            let models: Vec<Theirs> = v["models"].as_array().into_iter().flatten().filter_map(|m| serde_json::from_value(m.clone()).ok()).collect();
            let mine: Vec<String> = hub.units_from(true).iter().filter_map(|u| hub.key_of(&u.id)).chain(hub.workflow_keys().into_iter().map(|w| w.1)).collect();
            let shared = models.iter().filter(|m| mine.contains(&m.key)).count();
            let mut t = lock(&hub.two.there);
            if t.seen.is_none() {
                crate::log(&format!("multi-device sharing: {} is there ({} models)", p.name, models.len()));
            }
            // (its answer takes a moment to put together: the shortest seen is nearest to the truth)
            let rtt = if t.at == Some(at) && t.seen.is_some() { rtt.min(t.rtt) } else { rtt };
            *t = There {
                at: Some(at), seen: Some(Instant::now()), rtt, free: v["free"] == true, lends: v["lends"].as_bool(), uses: v["uses"].as_bool(), why: v["why"].as_str().unwrap_or("").chars().take(120).collect(),
                gpu: turns::clean_name(v["gpu"].as_str().unwrap_or("")), vram: v["vram"].as_f64().unwrap_or(0.0), models, shared, more: 0, error: String::new(),
            };
            drop(t);
            let more = hub.more().len();
            lock(&hub.two.there).more = more;
            let addrs = told_addrs(&v);
            if !addrs.is_empty() && addrs != p.addrs {
                if let Some(now) = lock(&hub.two.peer).as_mut() {
                    now.addrs = addrs.clone();
                }
                let there = lock(&hub.two.there).clone();
                let _ = hub.two.set_peer(Some(Peer { addrs, ..p }));
                *lock(&hub.two.there) = there;
            }
        }
        Err(e) => {
            let mut t = lock(&hub.two.there);
            if t.seen.is_some_and(|s| s.elapsed() > FRESH) || t.seen.is_none() {
                if t.seen.is_some() {
                    crate::log(&format!("multi-device sharing: {} is gone", p.name));
                }
                *t = There { error: e, ..Default::default() };
            }
        }
    }
}

/// Keeps the doors as the settings say and asks the other PC how it is, while the gateway runs.
pub(super) fn run(hub: Arc<Hub>) {
    if hub.two.running.swap(true, Ordering::Relaxed) {
        return;
    }
    if lock(&hub.two.file).is_none() {
        let file = lock(&hub.settings).packs_dir.with_file_name("two-pcs.json");
        hub.two.load(file);
    }
    let long_ago = || Instant::now().checked_sub(Duration::from_secs(3600)).unwrap_or_else(Instant::now);
    let (mut asked, mut looked, mut named, mut near) = (long_ago(), long_ago(), long_ago(), Instant::now());
    let mut asking: Option<std::thread::JoinHandle<()>> = None;
    while !hub.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
        if lock(&hub.two.invite).as_ref().is_some_and(|i| i.until <= Instant::now()) {
            *lock(&hub.two.invite) = None;
        }
        let paired = lock(&hub.two.peer).is_some();
        if !hub.two_on() || !(paired || lock(&hub.two.invite).is_some()) {
            lock(&hub.two.doors).clear();
            if !hub.two_on() && !lock(&hub.two.guests).is_empty() {
                hub.take_back();
            }
            lock(&hub.two.there).seen = None;
            (looked, named) = (long_ago(), long_ago());
            continue;
        }
        if looked.elapsed() > Duration::from_secs(10) {
            looked = Instant::now();
            // Tailscale's name for this PC changes about never, and asking starts a program
            let again = named.elapsed() > Duration::from_secs(1800);
            if again {
                named = Instant::now();
            }
            doors(&hub, again);
        }
        if !lock(&hub.settings).lends() && !lock(&hub.two.guests).is_empty() {
            hub.take_back();
        }
        let lost = lock(&hub.two.there).seen.is_none();
        if paired && asked.elapsed() > (if lost { ASK_EVERY * 2 } else { ASK_EVERY }) && asking.as_ref().is_none_or(|t| t.is_finished()) {
            asked = Instant::now();
            // back home: the local network again instead of Tailscale
            let nearest = near.elapsed() > Duration::from_secs(60);
            if nearest {
                near = Instant::now();
            }
            let h = hub.clone();
            asking = Some(std::thread::spawn(move || ask_status(&h, nearest)));
        }
    }
    lock(&hub.two.doors).clear();
    hub.take_back();
    lock(&hub.two.there).seen = None;
    hub.two.running.store(false, Ordering::Relaxed);
}

/// Listen where the other PC can reach this one: the local network's address, and 127.0.0.1 for Tailscale to pass on to.
fn doors(hub: &Arc<Hub>, ask_name: bool) {
    let port = lock(&hub.settings).two_port;
    let Ways { lan, tailnet } = Ways::of(hub);
    let mut want: Vec<Ipv4Addr> = crate::share::lan_ip().filter(|_| lan).into_iter().collect();
    let mut names: Vec<String> = want.iter().map(|ip| format!("{ip}:{port}")).collect();
    if tailnet {
        want.push(Ipv4Addr::LOCALHOST);
        let old = lock(&hub.two.names).iter().find(|n| n.contains(".") && n.split(':').next().is_some_and(|h| h.parse::<Ipv4Addr>().is_err())).cloned();
        names.extend(if ask_name { crate::share::tailnet_name().map(|n| format!("{n}:{port}")).or(old) } else { old });
    }
    let mut d = lock(&hub.two.doors);
    d.retain(|d| want.iter().any(|ip| d.at == SocketAddr::from((*ip, port))));
    let mut error = String::new();
    for ip in want {
        let at = SocketAddr::from((ip, port));
        if !d.iter().any(|d| d.at == at) {
            match open_door(hub, at) {
                Ok(x) => {
                    crate::log(&format!("multi-device sharing: listening on {at}"));
                    d.push(x);
                }
                Err(e) => error = format!("Couldn't listen on {at}: {e}"),
            }
        }
    }
    *lock(&hub.two.door_error) = error;
    *lock(&hub.two.names) = names;
}

/// A request's place on the other PC.
pub(super) struct Pick {
    /// the model's id there
    id: String,
    label: String,
    pub pc: String,
}

/// A model there that does what the one here does.
fn twin<'a>(models: &'a [Theirs], key: &str, ctx: u32, senses: (bool, bool), id: &str) -> Option<&'a Theirs> {
    models
        .iter()
        .filter(|m| m.key == key && (m.kind != "text" || ((m.ctx == 0 || m.ctx >= ctx) && (m.vision || !senses.0) && (m.audio || !senses.1))))
        // of several with the same file: the one of the same name, one that's loaded, the one with the least to load
        .min_by_key(|m| (!m.can, !m.id.eq_ignore_ascii_case(id), !m.loaded, m.ctx))
}

impl Hub {
    /// The other PC as it is now, when it can be asked for work.
    fn there(&self) -> Option<There> {
        if !self.two_on() || !lock(&self.settings).two_use {
            return None;
        }
        lock(&self.two.there).clone().seen.filter(|t| t.elapsed() < FRESH)?;
        Some(lock(&self.two.there).clone())
    }

    /// Should this request run on the other PC? `id`: the model here; `part`: an image model's workflow or own model;
    /// `voice`: the one it asks for, if it's speech.
    fn pick(&self, voice: &dyn Fn() -> Option<String>, id: &str, part: Option<&str>, ask: &Ask, load: usize) -> Option<Pick> {
        if is_guest(&ask.app) {
            return None; // it's from there
        }
        let there = self.there()?;
        let est = part.and_then(|p| self.workflow_est(id, Some(p)));
        let key = match self.service(id) {
            Some(s) if s.kind == "image" => match s.backend.as_str() {
                "comfy" => self.workflow_keys().into_iter().find(|w| Some(w.0.as_str()) == part)?.1,
                _ => format!("{}|{}", s.backend, part?.to_ascii_lowercase()),
            },
            _ => self.key_of(id)?,
        };
        let ctx = self.ctx_now(id); // (an app may have it running with more than the user set)
        let senses = if self.is_text(id) { self.info(id).map(|i| (i["vision"] == true, i["audio"] == true)).unwrap_or_default() } else { (false, false) };
        let m = twin(&there.models, &key, ctx, senses, id).filter(|m| m.can)?;
        // a voice saved only here
        if let Some(v) = Some(()).filter(|_| m.kind == "voice").and_then(|_| voice()) {
            let here = self.service(id).map(|s| services::voices(&s)).unwrap_or_default();
            if here.iter().any(|h| h.0 == v) && !m.voices.iter().any(|t| *t == v) {
                return None;
            }
        }
        // the app reserved it here, or says it's working: it stays here
        let leased = lock(&self.leases).values().any(|(m, _, a)| m == id && *a == ask.app) || lock(&self.sessions).values().any(|s| s.app == ask.app);
        let units = self.units_from(true);
        let here = self.side(&units, id, &ask.app, est);
        // (not when that would cost a model that's loaded here, if the user wants those kept)
        let keep = self.keeps() && !self.is_text(id) && here.as_ref().is_ok_and(|h| h.evicts > 0);
        if leased && here.is_ok() && !keep {
            return None;
        }
        let mut side = m.side.clone();
        side.busy |= lock(&self.two.out).iter().any(|o| o.id == m.id);
        let last = lock(&self.two.last).get(&(ask.app.clone(), id.to_string())).filter(|l| l.1.elapsed() < Duration::from_secs(600)).map(|l| l.0);
        let far = there.rtt.as_secs_f64();
        let net = far * 3.0 + load as f64 / if there.at.is_some_and(|a| over_tailscale(a.ip())) { 1.5e6 } else { 20e6 };
        let sooner = match (&here, lock(&self.settings).two_send.as_str()) {
            (Err(_), _) => true, // it can't run here at all now
            _ if keep => true,
            (_, "always") => true,
            (Ok(h), "busy") => h.busy || h.wait_s > 0.0,
            (Ok(h), _) => better(seconds(h, last == Some(true), 0.0), seconds(&side, last == Some(false), net)),
        };
        sooner.then(|| Pick { id: m.id.clone(), label: m.name.clone(), pc: self.two.peer_name() })
    }

    /// The user wants the models loaded here kept: a picture or speech that would unload one is made on the other PC.
    fn keeps(&self) -> bool {
        let s = lock(&self.settings);
        s.two_keep && s.two_use && s.two_lend
    }

    /// A model only the other PC has, by its id or name there (a voice or image model: by its id).
    pub(super) fn only_there(&self, name: Option<&str>, kind: &str, ask: &Ask) -> Option<(Pick, Result<(), String>)> {
        let n = name?.trim().to_ascii_lowercase();
        if n.is_empty() || is_guest(&ask.app) || self.resolve_known(&n).is_some() {
            return None;
        }
        let m = self.more().into_iter().find(|m| m.kind == kind && (m.id.to_ascii_lowercase() == n || (kind == "text" && [&m.name, &listed(&m.name, &self.two.peer_name())].iter().any(|x| x.to_ascii_lowercase() == n))))?;
        let pc = self.two.peer_name();
        let can = if m.can { Ok(()) } else { Err(format!("{} is on {pc}, and {}", m.name, m.why)) };
        Some((Pick { id: m.id, label: m.name, pc }, can))
    }

    /// The models that are only on the other PC: chat models, and with `two_keep` voice and image models too.
    fn more(&self) -> Vec<Theirs> {
        let Some(t) = self.there() else { return vec![] };
        let ids: Vec<String> = {
            let text = lock(&self.text);
            text.models.iter().map(|m| m.id.clone()).collect::<Vec<_>>()
        };
        let keys: Vec<String> = ids.iter().filter_map(|id| self.key_of(id)).collect();
        // (voices and pictures: only by the same name here, else apps would get voices they never saw)
        let (texts, others): (Vec<Theirs>, Vec<Theirs>) = t.models.into_iter().partition(|m| m.kind == "text");
        let mut out: Vec<Theirs> = texts.into_iter().filter(|m| !keys.contains(&m.key) && !ids.iter().any(|i| i.eq_ignore_ascii_case(&m.id))).collect();
        if self.keeps() {
            out.extend(self.not_here(others));
        }
        out
    }

    /// Of the other PC's voice, speech-to-text and image models, those this PC hasn't got.
    fn not_here(&self, theirs: Vec<Theirs>) -> Vec<Theirs> {
        let services = self.services();
        let mut keys: Vec<String> = services.iter().filter_map(|s| self.key_of(&s.id)).collect();
        let mut ids: Vec<String> = services.iter().map(|s| s.id.to_ascii_lowercase()).collect();
        // an image app whose models aren't known (it isn't running): any of them may be here
        let mut unknown: Vec<String> = vec![];
        for s in services.iter().filter(|s| s.kind == "image") {
            if s.backend == "comfy" {
                for (name, key, _) in self.workflow_keys() {
                    ids.push(format!("{}:{name}", s.id).to_ascii_lowercase());
                    keys.push(key);
                }
            } else {
                match lock(&self.app_models).get(&s.id) {
                    Some((_, m)) => keys.extend(m.iter().map(|m| format!("{}|{}", s.backend, m.to_ascii_lowercase()))),
                    None => unknown.push(s.backend.clone()),
                }
            }
        }
        theirs
            .into_iter()
            .filter(|m| !keys.contains(&m.key) && !ids.contains(&m.id.to_ascii_lowercase()) && !unknown.contains(&m.backend))
            .map(|mut m| {
                // "comfyui:quick" is called quick there, not ComfyUI
                if let Some((_, w)) = m.id.split_once(':').filter(|_| m.kind == "image") {
                    m.name = w.into();
                }
                m
            })
            .collect()
    }

    /// The voice models only there, for GET /v1/audio/voices (`want`: just that one).
    pub(super) fn more_voices(&self, want: Option<&str>) -> (Vec<Value>, Vec<Value>) {
        let pc = self.two.peer_name();
        let (mut voices, mut models) = (vec![], vec![]);
        if self.keeps() {
            for m in self.more().into_iter().filter(|m| m.kind == "voice" && want.is_none_or(|w| w.eq_ignore_ascii_case(&m.id))) {
                models.push(json!({ "id": m.id, "name": listed(&m.name, &pc), "voices": m.voices.len(), "default": false, "on": pc }));
                voices.extend(m.voices.iter().map(|v| json!({ "id": v, "name": v, "model": m.id, "description": "", "on": pc })));
            }
        }
        (voices, models)
    }

    /// `also_on` in GET /v1/models, with `two_keep`: using this voice or image model here would unload another one, and the
    /// other PC (this one's name) would take it now. ComfyUI: with the default workflow.
    pub(super) fn also_on(&self, id: &str) -> Option<String> {
        if !self.keeps() {
            return None;
        }
        let s = self.service(id)?;
        let part = (s.backend == "comfy").then(|| lock(&self.settings).comfy_workflow.clone());
        let ask = Ask::from("");
        let est = part.as_deref().and_then(|p| self.workflow_est(id, Some(p)));
        let unloads = self.side(&self.units_from(true), id, "", est).is_ok_and(|h| h.evicts > 0);
        self.pick(&|| None, id, part.as_deref(), &ask, 0).filter(|_| unloads).map(|p| p.pc)
    }

    /// GET /x/plan with `two_keep`: the model's id and the answer, when a picture or speech would be made on the other PC
    /// now, or could only be made there. None: what this PC would do counts.
    pub(super) fn plan_there(&self, name: &str, voice: Option<String>, ask: &Ask) -> Option<(String, Value)> {
        if !self.keeps() {
            return None;
        }
        let answer = |id: &str, pc: &str, at: &str, can: Result<(), String>| {
            let m = self.there().unwrap_or_default().models.into_iter().find(|m| m.id == at).unwrap_or_default();
            let mut v = json!({ "model": id, "loaded": m.loaded, "can_load": can.is_ok(), "would_unload": [], "waits_for": [], "waits_at_most_s": 0,
                                "needs_vram_gb": m.vram, "needs_ram_gb": m.ram, "on": pc });
            if let Err(why) = can {
                v["reason"] = json!(why);
            }
            (id.to_string(), v)
        };
        if let Some((p, can)) = ["voice", "hearing", "image"].iter().find_map(|k| self.only_there(Some(name), k, ask)) {
            return Some(answer(&p.id, &p.pc, &p.id, can));
        }
        let (base, part) = name.split_once(':').filter(|(b, _)| self.service(b).is_some()).map(|(b, w)| (b, Some(w.to_string()))).unwrap_or((name, None));
        let s = self.service(&self.resolve_known(base)?)?;
        let part = part.or_else(|| (s.backend == "comfy").then(|| lock(&self.settings).comfy_workflow.clone()));
        let p = self.pick(&|| voice.clone(), &s.id, part.as_deref().filter(|_| s.kind == "image"), ask, 0)?;
        Some(answer(&s.id, &p.pc, &p.id, Ok(())))
    }

    /// Those, for GET /v1/models.
    pub(super) fn more_json(&self) -> Vec<Value> {
        let pc = self.two.peer_name();
        self.more()
            .into_iter()
            .map(|m| json!({ "id": m.id, "object": "model", "owned_by": "local", "name": listed(&m.name, &pc), "kind": m.kind, "backend": m.backend, "on": pc,
                             "loaded": m.loaded, "policy": "auto", "large": m.large, "vram_gb": m.vram, "ram_gb": m.ram, "current": false, "busy": m.busy,
                             "available": m.can, "last_app": null, "last_used_s": null }))
            .collect()
    }

    /// GET /x/info for one of those.
    pub(super) fn more_info(&self, name: &str) -> Option<Value> {
        let n = name.trim().to_ascii_lowercase();
        let m = self.more().into_iter().find(|m| m.id.to_ascii_lowercase() == n)?;
        // (only chat models have more to say)
        let mut v = if m.kind == "text" { m.info } else { json!({ "id": m.id, "name": m.name, "kind": m.kind, "backend": m.backend, "loaded": m.loaded }) };
        if let Some(o) = v.as_object_mut() {
            o.insert("on".into(), json!(self.two.peer_name()));
            o.insert("current".into(), json!(false));
        }
        v.is_object().then_some(v)
    }

    fn went(&self, app: &str, id: &str, there: bool) {
        let mut l = lock(&self.two.last);
        l.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(600));
        l.insert((app.into(), id.into()), (there, Instant::now()));
    }
}

/// The voice a request for speech names.
fn voice_of(req: &Request) -> Option<String> {
    req.json()["voice"].as_str().map(str::to_string)
}

fn listed(name: &str, pc: &str) -> String {
    format!("{name} (on {pc})")
}

/// Why a request didn't go to the other PC.
enum No {
    /// it said no, or isn't there
    Refused(String),
    /// not now: it's in use there
    Later(String),
    /// the app stopped waiting
    Gone,
}

/// Counts a request there until it's dropped.
pub(super) struct Away<'a> {
    hub: &'a Hub,
    n: u64,
}

impl Drop for Away<'_> {
    fn drop(&mut self) {
        lock(&self.hub.two.out).retain(|o| o.n != self.n);
    }
}

/// Ask the other PC to run it; once it says yes (the model is loaded there by then), a connection that leads to its gateway.
fn dial(hub: &Hub, p: &Pick, path: &str, alive: &dyn Fn() -> bool) -> Result<TcpStream, No> {
    let refused = |e: &str| No::Refused(e.into());
    let Some(peer) = lock(&hub.two.peer).clone() else { return Err(refused("not paired")) };
    let at = lock(&hub.two.there).at;
    let (_, mut r, mut w) = reach(&peer, at, Ways::of(hub)).map_err(No::Refused)?;
    w.json(&json!({ "do": "run", "model": p.id, "path": path })).map_err(|_| refused("it broke off"))?;
    let until = Instant::now() + Duration::from_secs(600);
    if !r.wait(&|| alive() && Instant::now() < until) {
        return Err(if alive() { refused("it broke off") } else { No::Gone });
    }
    r.patience(Some(Duration::from_secs(10)));
    let v = r.json(8 << 10).map_err(|_| refused("it broke off"))?;
    if v["ok"] != true {
        let why = v["why"].as_str().unwrap_or("it said no").chars().take(120).collect();
        return Err(if v["later"] == true { No::Later(why) } else { No::Refused(why) });
    }
    r.patience(None);
    let (outer, inner) = link::pair().map_err(|_| refused("no connection within this PC"))?;
    std::thread::spawn(move || link::carry(inner, r, w));
    Ok(outer)
}

/// Try the other PC for this request: a connection to send it on, already counted. None: run it here.
/// `Some(Err)`: the app is gone.
fn go<'a>(hub: &'a Hub, p: &Pick, path: &str, id: &str, ask: &Ask, alive: &dyn Fn() -> bool) -> Result<(TcpStream, Away<'a>), No> {
    let n = hub.tickets.fetch_add(1, Ordering::Relaxed);
    lock(&hub.two.out).push(Out { n, id: p.id.clone(), label: p.label.clone(), app: ask.app.clone() });
    let away = Away { hub, n };
    match dial(hub, p, path, alive) {
        Ok(s) => {
            hub.went(&ask.app, id, true);
            Ok((s, away))
        }
        Err(e) => {
            if let No::Refused(why) | No::Later(why) = &e {
                crate::log(&format!("multi-device sharing: {} can't take {}: {why}", p.pc, p.id));
                // until it says how it is again
                if let Some(m) = lock(&hub.two.there).models.iter_mut().find(|m| m.id == p.id) {
                    (m.can, m.why) = (false, why.clone());
                }
            }
            Err(e)
        }
    }
}

/// For chat, speech and the like: run it on the other PC if that's better. Some: answered (status, what the log says).
pub(super) fn try_there(hub: &Arc<Hub>, c: &mut TcpStream, req: &Request, id: &str, ask: &Ask) -> Option<(u16, String)> {
    let Some(p) = hub.pick(&|| voice_of(req), id, None, ask, req.body.len()) else {
        if hub.two_on() {
            hub.went(&ask.app, id, false);
        }
        return None;
    };
    let path = req.path().to_string();
    match go(hub, &p, &path, id, ask, &|| !client_gone(c)) {
        Ok((s, _away)) => Some((proxy_over(c, req.naming(&p.id).as_ref().unwrap_or(req), s, 0, &path), format!("{id} on {}", p.pc))),
        Err(No::Gone) => Some((499, id.into())),
        Err(No::Refused(_) | No::Later(_)) => {
            hub.went(&ask.app, id, false);
            None
        }
    }
}

/// The same for a model only the other PC has: there's no "else here".
pub(super) fn there_only(hub: &Arc<Hub>, c: &mut TcpStream, req: &Request, found: (Pick, Result<(), String>), ask: &Ask) -> (u16, String) {
    let (p, can) = found;
    let shown = format!("{} on {}", p.id, p.pc);
    if let Err(why) = can {
        return (error(c, 503, &why), shown);
    }
    let path = req.path().to_string();
    match go(hub, &p, &path, &p.id, ask, &|| !client_gone(c)) {
        Ok((s, _away)) => (proxy_over(c, req.naming(&p.id).as_ref().unwrap_or(req), s, 0, &path), shown),
        Err(No::Gone) => (499, shown),
        Err(No::Refused(why) | No::Later(why)) => (error(c, 503, &format!("{} is on {}, and {why}", p.label, p.pc)), shown),
    }
}

// ---- a client's requests: all of them go to the other PC ---------------------------------------------------------------

impl Hub {
    /// Does this app's request belong on the other PC, whatever it is?
    pub(super) fn sends_all(&self, ask: &Ask) -> bool {
        // (while it can't be reached: here, if the user wants that)
        ask.by_request && !is_guest(&ask.app) && self.client() && !(lock(&self.settings).two_fallback && self.there().is_none())
    }

    /// The model there for a name an app uses here: that one, or the same file as this PC's of that name. None: it's no
    /// model's name at all.
    fn exact(&self, name: &str, kind: &str) -> Result<Option<Theirs>, (u16, String)> {
        let pc = self.two.peer_name();
        let Some(there) = self.there() else {
            return Err((503, format!("{pc} can't be reached, and this PC is set to Client Only")));
        };
        let of: Vec<&Theirs> = there.models.iter().filter(|m| m.kind == kind).collect();
        let n = name.trim();
        let named = |x: &str| {
            let (x, n) = (x.strip_suffix(":latest").unwrap_or(x), n.strip_suffix(":latest").unwrap_or(n));
            !n.is_empty() && (x.eq_ignore_ascii_case(n) || plain(x).eq_ignore_ascii_case(n))
        };
        if let Some(m) = of.iter().find(|m| named(&m.id)).or_else(|| of.iter().find(|m| named(&m.name) || named(&listed(&m.name, &pc)))) {
            return Ok(Some((*m).clone()));
        }
        if let Some(id) = self.resolve_known(n).filter(|_| !n.is_empty()) {
            let key = self.key_of(&id);
            return match of.iter().find(|m| Some(&m.key) == key.as_ref()) {
                Some(m) => Ok(Some((*m).clone())),
                None => Err((404, format!("{n} isn't on {pc}, and this PC is set to Client Only"))),
            };
        }
        // an image app by its own name: "comfyui" for "comfyui:quick"
        Ok(of.iter().find(|m| m.kind == "image" && m.id.split(':').next().is_some_and(named)).map(|m| (*m).clone()))
    }

    /// The same, and for any other name the one that's loaded there or picked.
    fn place(&self, name: &str, kind: &str) -> Result<Theirs, (u16, String)> {
        if let Some(m) = self.exact(name, kind)? {
            return Ok(m);
        }
        let there = self.there().unwrap_or_default();
        let of: Vec<&Theirs> = there.models.iter().filter(|m| m.kind == kind).collect();
        of.iter().find(|m| m.loaded).or_else(|| of.iter().find(|m| m.info["current"] == true)).or(of.first()).map(|m| (*m).clone())
            .ok_or_else(|| (503, format!("{} has no model for this, and this PC is set to Client Only", self.two.peer_name())))
    }

    /// A model there of any kind, by its name.
    fn find_there(&self, name: &str) -> Result<Theirs, (u16, String)> {
        let mut why = (404, format!("no model called {name}"));
        for kind in ["text", "voice", "hearing", "image"] {
            match self.exact(name, kind) {
                Ok(Some(m)) => return Ok(m),
                Ok(None) => {}
                Err(e) => why = e,
            }
        }
        Err(why)
    }

    /// What it has, for GET /v1/models here.
    fn all_json(&self) -> Vec<Value> {
        let pc = self.two.peer_name();
        let t = self.there().unwrap_or_default();
        t.models.iter().map(|m| {
            let mut v = json!({ "id": m.id, "object": "model", "owned_by": "local", "name": m.name, "kind": m.kind, "backend": m.backend, "on": pc,
                                "loaded": m.loaded, "policy": "auto", "large": m.large, "vram_gb": m.vram, "ram_gb": m.ram, "busy": m.busy, "available": true });
            if m.kind == "text" {
                v["current"] = json!(m.info["current"] == true);
            }
            v
        }).collect()
    }
}

/// As `go`, for a request that can't run here: while the other PC is in use it waits, as long as the app does.
fn go_or_wait<'a>(hub: &'a Hub, m: &Theirs, path: &str, ask: &Ask, alive: &dyn Fn() -> bool) -> Result<(TcpStream, Away<'a>, Pick), (u16, String)> {
    let p = Pick { id: m.id.clone(), label: m.name.clone(), pc: hub.two.peer_name() };
    let until = Instant::now() + if lock(&hub.settings).two_wait { WAITS } else { Duration::ZERO };
    loop {
        match go(hub, &p, path, &p.id, ask, alive) {
            Ok((s, away)) => return Ok((s, away, p)),
            Err(No::Gone) => return Err((499, "cancelled".into())),
            Err(No::Later(_)) if Instant::now() < until => {
                let next = Instant::now() + Duration::from_secs(2);
                while Instant::now() < next {
                    if !alive() {
                        return Err((499, "cancelled".into()));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            Err(No::Refused(why) | No::Later(why)) => return Err((503, format!("{} is on {}, and {why}", p.label, p.pc))),
        }
    }
}

/// A connection to a model there for Ollama's calls, and the model.
pub(super) fn sent<'a>(hub: &'a Arc<Hub>, name: &str, path: &str, ask: &Ask, alive: &dyn Fn() -> bool) -> Result<(TcpStream, String, String, Away<'a>), (u16, String)> {
    let m = hub.place(name, "text")?;
    let (s, away, p) = go_or_wait(hub, &m, path, ask, alive)?;
    Ok((s, p.id, p.pc, away))
}

/// GET /x/info of a model there; `any`: for a name nobody knows, of the chat model it would get.
pub(super) fn info_there(hub: &Hub, name: &str, any: bool) -> Result<Value, (u16, String)> {
    let m = if any { hub.place(name, "text")? } else { hub.find_there(name)? };
    let mut v = if m.info.is_object() { m.info } else { json!({ "id": m.id, "name": m.name, "kind": m.kind }) };
    v["on"] = json!(hub.two.peer_name());
    v["loaded"] = json!(m.loaded);
    Ok(v)
}

/// The text models there, for Ollama's lists: (id, loaded, VRAM, RAM, context).
pub(super) fn texts_there(hub: &Hub) -> Vec<(String, bool, f64, f64, u32)> {
    hub.there().unwrap_or_default().models.into_iter().filter(|m| m.kind == "text").map(|m| (m.id, m.loaded, m.vram, m.ram, m.ctx)).collect()
}

/// What an app asks for on a PC that's only a client. None: it's nothing a model does.
pub(super) fn client_route(hub: &Arc<Hub>, c: &mut TcpStream, req: &Request, path: &str, ask: &Ask) -> Option<(u16, String)> {
    let kind = match (req.method.as_str(), path) {
        ("GET", "/v1/models") => {
            let all = req.target.contains("all=1") || req.target.contains("all=true");
            let data: Vec<Value> = hub.all_json().into_iter().filter(|m| all || m["kind"] == "text").collect();
            return Some((respond(c, 200, &json!({ "object": "list", "data": data })), String::new()));
        }
        ("GET", "/v1/audio/voices") => {
            let want = query(&req.target, "model");
            let (mut voices, mut models) = (vec![], vec![]);
            for m in hub.there().unwrap_or_default().models.iter().filter(|m| m.kind == "voice" && want.as_deref().is_none_or(|w| w.eq_ignore_ascii_case(&m.id))) {
                models.push(json!({ "id": m.id, "name": m.name, "voices": m.voices.len(), "default": models.is_empty() }));
                voices.extend(m.voices.iter().map(|v| json!({ "id": v, "name": v, "model": m.id })));
            }
            return Some((respond(c, 200, &json!({ "voices": voices, "models": models })), String::new()));
        }
        ("GET", "/x/info") => {
            let name = query(&req.target, "model").unwrap_or_default();
            return Some(match info_there(hub, &name, false) {
                Ok(v) => (respond(c, 200, &v), name),
                Err((code, e)) => (error(c, code, &e), name),
            });
        }
        // it loads there with the first request
        ("POST", "/x/load") => {
            let name = req.model().unwrap_or_default();
            return Some(match hub.find_there(&name) {
                Ok(m) => (respond(c, 200, &json!({ "model": m.id, "loaded": m.loaded, "ctx": m.ctx, "on": hub.two.peer_name() })), m.id),
                Err((code, e)) => (error(c, code, &e), name),
            });
        }
        ("POST", "/v1/chat/completions" | "/v1/completions" | "/v1/responses" | "/v1/embeddings" | "/v1/messages") => "text",
        ("POST", "/v1/audio/speech") => "voice",
        ("POST", "/v1/audio/transcriptions") => "hearing",
        _ => return None,
    };
    let name = req.model().unwrap_or_default();
    let m = match hub.place(&name, kind) {
        Ok(m) => m,
        Err((code, e)) => return Some((error(c, code, &e), name)),
    };
    let shown = format!("{} on {}", m.id, hub.two.peer_name());
    Some(match go_or_wait(hub, &m, path, ask, &|| !client_gone(c)) {
        Ok((s, _away, p)) => (proxy_over(c, req.naming(&p.id).as_ref().unwrap_or(req), s, 0, path), shown),
        Err((499, _)) => (499, shown),
        Err((code, e)) => (error(c, code, &e), shown),
    })
}

/// Send a request to a model there and read the whole answer.
fn whole(mut conn: TcpStream, path: &str, body: &Value, alive: &dyn Fn() -> bool) -> Result<(u16, Value), Option<()>> {
    let r = Request { method: "POST".into(), target: path.into(), headers: vec![("Content-Type".into(), "application/json".into())], body: body.to_string().into_bytes() };
    if conn.write_all(forward_head(&r, 0, path).as_bytes()).and_then(|_| conn.write_all(&r.body)).is_err() {
        return Err(Some(()));
    }
    let _ = conn.set_read_timeout(Some(Duration::from_millis(300)));
    let (mut all, mut buf) = (vec![], vec![0u8; 64 << 10]);
    loop {
        match conn.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => all.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if !alive() {
                    return Err(None); // letting go of the connection stops it there
                }
            }
            Err(_) => return Err(Some(())),
        }
    }
    let (code, out) = parse_response(&all).ok_or(Some(()))?;
    Ok((code, serde_json::from_slice::<Value>(&out).map_err(|_| Some(()))?))
}

/// Embeddings from a model there (Ollama's calls): the server's own answer.
pub(super) fn embeddings(hub: &Arc<Hub>, name: &str, input: &Value, ask: &Ask, alive: &dyn Fn() -> bool) -> Result<(u16, Value, String), (u16, String)> {
    let path = "/v1/embeddings";
    let (s, id, pc, _away) = sent(hub, name, path, ask, alive)?;
    match whole(s, path, &json!({ "model": id, "input": input }), alive) {
        Ok((code, v)) => Ok((code, v, format!("{id} on {pc}"))),
        Err(None) => Err((499, "cancelled".into())),
        Err(Some(())) => Err((502, format!("{pc} broke off"))),
    }
}

/// For Ollama's calls, which the tray translates itself: the connection, and the model's id there.
pub(super) fn connection<'a>(hub: &'a Arc<Hub>, req: &Request, path: &str, id: &str, ask: &Ask, alive: &dyn Fn() -> bool) -> Option<(TcpStream, String, String, Away<'a>)> {
    let p = hub.pick(&|| voice_of(req), id, None, ask, req.body.len())?;
    let (s, away) = go(hub, &p, path, id, ask, alive).ok()?;
    Some((s, p.id, p.pc, away))
}

/// A picture on the other PC. None: make it here. `s`: the image app here (none on a client without one).
pub(super) fn picture(hub: &Arc<Hub>, req: &Request, s: Option<&Service>, body: &Value, ask: &Ask, job: &Arc<Job>, alive: &dyn Fn() -> bool) -> Option<Result<Value, (u16, String)>> {
    if !hub.two_on() {
        return None;
    }
    let path = "/v1/images/generations";
    let named = body["workflow"].as_str().or(body["model"].as_str().and_then(|m| m.split_once(':')).map(|(_, w)| w)).map(str::to_string);
    let (conn, _away, p) = if hub.sends_all(ask) {
        // "quick", asked for as a workflow: "comfyui:quick" there
        let name = match body["workflow"].as_str() {
            Some(w) => hub.there().unwrap_or_default().models.iter().find(|m| m.kind == "image" && m.id.split_once(':').is_some_and(|(_, x)| x.eq_ignore_ascii_case(w))).map(|m| m.id.clone()).unwrap_or_else(|| w.into()),
            None => body["model"].as_str().unwrap_or("").to_string(),
        };
        match hub.place(&name, "image").and_then(|m| go_or_wait(hub, &m, path, ask, alive)) {
            Ok(x) => x,
            Err(e) => return Some(Err(e)),
        }
    } else if let Some((p, can)) = hub.only_there(body["model"].as_str(), "image", ask) {
        // only there: there's no "make it here"
        if let Err(why) = can {
            return Some(Err((503, why)));
        }
        match go(hub, &p, path, &p.id, ask, alive) {
            Ok((c, a)) => (c, a, p),
            Err(No::Gone) => return Some(Err((499, "cancelled".into()))),
            Err(No::Refused(why) | No::Later(why)) => return Some(Err((503, format!("{} is on {}, and {why}", p.label, p.pc)))),
        }
    } else {
        let s = s?;
        let part = if s.backend == "comfy" {
            let dir = lock(&hub.settings).comfy_workflows.clone();
            let name = named.unwrap_or_else(|| lock(&hub.settings).comfy_workflow.clone());
            let sent = pictures::sent(body).ok()?.len();
            if sent > 0 { picture_workflow(&workflows(&dir), &name, sent).ok()? } else { name }
        } else {
            named?
        };
        let p = hub.pick(&|| None, &s.id, Some(&part), ask, req.body.len())?;
        match go(hub, &p, path, &s.id, ask, alive) {
            Ok((c, a)) => (c, a, p),
            Err(No::Gone) => return Some(Err((499, "cancelled".into()))),
            Err(No::Refused(_) | No::Later(_)) => return None,
        }
    };
    job.set("drawing");
    let mut b = body.clone();
    if let Some(o) = b.as_object_mut() {
        o.insert("model".into(), json!(p.id));
        o.remove("workflow");
        o.remove("job");
    }
    Some(match whole(conn, path, &b, alive) {
        Err(None) => Err((499, "cancelled".into())),
        Err(Some(())) => Err((502, format!("{} broke off", p.pc))),
        Ok((200, mut v)) => {
            v["job"] = json!(job.id);
            v["on"] = json!(p.pc);
            Ok(v)
        }
        Ok((code, v)) => Err((code, v["error"]["message"].as_str().unwrap_or("it didn't work there").chars().take(300).collect())),
    })
}

// ---- for Settings and the panel -------------------------------------------------------------------------------------

impl Hub {
    /// Show a code for the other PC to pair with.
    pub fn two_invite(&self) {
        *lock(&self.two.invite) = Some(Invite { code: link::new_code(), until: Instant::now() + CODE_FOR, tries: 0 });
    }

    pub fn two_no_invite(&self) {
        *lock(&self.two.invite) = None;
    }

    /// Pair with the PC at `address` that shows `code`.
    pub fn two_join(self: &Arc<Self>, address: &str, code: &str) -> Result<String, String> {
        let addr = read_address(address).ok_or("That address can't be right: it looks like 192.168.1.20")?;
        let secret = link::code_secret(code).ok_or("The code has 16 letters and digits")?;
        let found: Vec<SocketAddr> = addr.to_socket_addrs().map_err(|_| format!("There's no PC called {address} here"))?.collect();
        let mut why = "That PC doesn't answer. Is the code showing there, and does its firewall let QwkTray in?".to_string();
        let ways = Ways::of(self);
        if !found.iter().any(|a| ways.may(a.ip())) {
            return Err(if ways.tailnet { "That address is on the local network, which is off below" } else { "That way to reach it is off below" }.into());
        }
        for at in found.into_iter().filter(|a| ways.may(a.ip())) {
            match link::connect(at, For::Pairing, &secret, Duration::from_secs(4)) {
                Ok((mut r, mut w)) => {
                    let broke = |_| "The other PC broke off: try again".to_string();
                    if lock(&self.two.names).is_empty() {
                        // (not listening yet, but where it will be)
                        doors(self, true);
                    }
                    w.json(&json!({ "name": pc_name(), "addrs": *lock(&self.two.names), "me": self.two.me() })).map_err(broke)?;
                    r.patience(Some(Duration::from_secs(10)));
                    let v = r.json(8 << 10).map_err(broke)?;
                    if let Some(e) = v["error"].as_str() {
                        return Err(format!("Couldn't pair: {}", e.chars().take(120).collect::<String>()));
                    }
                    let secret = Secret::try_from(unbase64(v["secret"].as_str().unwrap_or(""))).map_err(|_| "The other PC answered something else: is it the same version?".to_string())?;
                    // the address that worked comes first: the ones it gives may not all be reachable from here
                    let mut addrs = vec![addr.clone()];
                    addrs.extend(told_addrs(&v).into_iter().filter(|a| *a != addr));
                    let p = Peer { name: told_name(&v), addrs, secret };
                    let name = p.name.clone();
                    self.two.set_peer(Some(p))?;
                    w.json(&json!({ "ok": true })).map_err(broke)?;
                    let _ = w.finish();
                    crate::log(&format!("multi-device sharing: paired with {name}"));
                    return Ok(name);
                }
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => why = "The code isn't right, or it's used up: show a new one there".into(),
                Err(_) => {}
            }
        }
        Err(why)
    }

    /// End the pairing, here and (if it can be reached) there.
    pub fn two_unpair(&self) -> Result<(), String> {
        let p = lock(&self.two.peer).clone();
        let at = lock(&self.two.there).at;
        self.take_back();
        self.two.set_peer(None)?;
        crate::log("multi-device sharing: pairing ended");
        if let Some(p) = p {
            std::thread::spawn(move || {
                if let Ok((_, _r, mut w)) = reach(&p, at, Ways::ALL) {
                    let _ = w.json(&json!({ "do": "unpair" })).and_then(|_| w.finish());
                    std::thread::sleep(Duration::from_millis(500));
                }
            });
        }
        Ok(())
    }

    /// Whether Tailscale should pass this port on.
    pub fn two_listens(&self) -> bool {
        self.two_on() && (lock(&self.two.peer).is_some() || lock(&self.two.invite).is_some())
    }

    pub fn two_paired(&self) -> bool {
        lock(&self.two.peer).is_some()
    }

    pub fn two_view(&self) -> View {
        let mut v = View::default();
        if !self.two_on() {
            return v;
        }
        if let Some(i) = lock(&self.two.invite).as_ref().filter(|i| i.until > Instant::now()) {
            v.code = i.code.clone();
            v.code_mins = (i.until - Instant::now()).as_secs().div_ceil(60);
        }
        v.addrs = lock(&self.two.names).iter().map(|a| a.strip_suffix(&format!(":{PORT}")).unwrap_or(a).to_string()).collect();
        v.error = lock(&self.two.door_error).clone();
        v.guest = lock(&self.two.guests).first().map(|g| g.model.clone()).map(|m| lock(&self.settings).model_label(&m)).unwrap_or_default();
        let out = lock(&self.two.out).clone();
        v.out = out.first().map(|o| if out.len() == 1 { format!("{} for {}", o.label, o.app) } else { format!("{} and {} more", o.label, out.len() - 1) }).unwrap_or_default();
        let Some(p) = lock(&self.two.peer).clone() else { return v };
        (v.paired, v.name) = (true, p.name);
        let t = lock(&self.two.there).clone();
        match (t.seen, t.at) {
            (Some(_), Some(at)) => {
                v.reachable = true;
                let how = if over_tailscale(at.ip()) { "Tailscale" } else { "your network" };
                v.line = if t.free { "Free".into() } else { format!("Not free: {}", if t.why.is_empty() { "busy" } else { &t.why }) };
                let ms = t.rtt.as_millis();
                v.detail = format!("{}{} · over {how}, {}", t.gpu, if t.vram > 0.0 { format!(" {:.0} GB", t.vram) } else { String::new() }, if ms == 0 { "under 1 ms".into() } else { format!("{ms} ms") });
                (v.shared, v.more) = (t.shared, t.more);
                let s = lock(&self.settings);
                let nothing = match (s.two_lend, s.two_use, t.lends, t.uses) {
                    (_, false, _, Some(false)) => "Nothing is shared: both PCs are set to Server only. Turn that off on one, or set one to Client Only.",
                    (false, _, Some(false), _) => "Nothing is shared: both PCs are set to Client Only. Set one to Default.",
                    _ => "",
                };
                if v.error.is_empty() {
                    v.error = nothing.into();
                }
                v.free = t.free;
            }
            _ => v.line = if t.error.is_empty() { "Looking for it…".into() } else { format!("Can't reach it: {}", t.error) },
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_hub;
    use super::*;

    fn side(loaded: bool, work_s: f64) -> Side {
        Side { loaded, load_s: 10.0, work_s, ..Default::default() }
    }

    #[test]
    fn the_pc_that_is_done_first_gets_it() {
        let go = |h: &Side, t: &Side, last: Option<bool>| better(seconds(h, last == Some(true), 0.0), seconds(t, last == Some(false), 0.01));
        // the same on both: here
        assert!(!go(&side(true, 10.0), &side(true, 10.0), None) && !go(&side(false, 10.0), &side(false, 10.0), None));
        // loaded there, not here
        assert!(go(&side(false, 10.0), &side(true, 10.0), None) && !go(&side(true, 10.0), &side(false, 10.0), None));
        // both loaded, but this one is answering somebody else
        assert!(go(&Side { busy: true, ..side(true, 10.0) }, &side(true, 10.0), None));
        // another app has the card here
        assert!(go(&Side { wait_s: 60.0, ..side(false, 10.0) }, &side(false, 10.0), None));
        // it would push out another model here (images here, chat there)
        assert!(go(&Side { evicts: 1, ..side(false, 10.0) }, &side(false, 10.0), None));
        // much faster there: worth loading it. A little faster isn't
        assert!(go(&side(true, 35.0), &side(false, 10.0), None) && !go(&side(true, 11.0), &side(true, 10.0), None));
        // a chat stays where it was read already
        assert!(go(&side(true, 16.0), &side(true, 11.0), None) && !go(&side(true, 16.0), &side(true, 11.0), Some(false)));
        assert!(go(&side(true, 10.0), &side(true, 10.0), Some(true)));
    }

    #[test]
    fn addresses_as_people_type_them() {
        for (typed, want) in [("192.168.1.20", "192.168.1.20:8097"), (" laptop ", "laptop:8097"), ("http://laptop:9000/", "laptop:9000"), ("pc.example.ts.net", "pc.example.ts.net:8097"),
                              ("fd7a:115c:a1e0::5", "[fd7a:115c:a1e0::5]:8097"), ("[::1]:9000", "[::1]:9000")] {
            assert_eq!(read_address(typed).as_deref(), Some(want), "{typed}");
        }
        for bad in ["", "a b", "laptop:0", "laptop:x", "a/b", "\"&calc"] {
            assert_eq!(read_address(bad), None, "{bad}");
        }
        assert!(over_tailscale("100.101.1.2".parse().unwrap()) && !over_tailscale("100.1.1.2".parse().unwrap()) && !over_tailscale("192.168.1.2".parse().unwrap()));
    }

    #[test]
    fn the_same_file_with_at_least_as_much_context() {
        let m = |id: &str, ctx: u32, vision: bool| Theirs { id: id.into(), kind: "text".into(), key: "gguf|x|1".into(), ctx, vision, can: true, ..Default::default() };
        let all = [m("small", 8192, true), m("blind", 65536, false), m("big", 65536, true), m("right", 32768, true)];
        assert_eq!(twin(&all, "gguf|x|1", 16384, (true, false), "mine").unwrap().id, "right", "the least that's enough");
        assert_eq!(twin(&all, "gguf|x|1", 16384, (false, false), "Blind").unwrap().id, "blind", "the same name");
        assert!(twin(&all, "gguf|x|1", 16384, (true, true), "mine").is_none(), "none of them hears");
        assert!(twin(&all, "gguf|x|2", 0, (false, false), "mine").is_none(), "another file");
    }

    // ---- two whole trays (without windows), with stand-ins for the models' servers ----

    /// A stand-in for a model's server: streams who it is and what it was asked, slowly if told to.
    fn model_server(name: &'static str, pieces: usize) -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (served, broke) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (s2, b2) = (served.clone(), broke.clone());
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (s2, b2) = (s2.clone(), b2.clone());
                std::thread::spawn(move || {
                    let mut c = c;
                    let mut r = BufReader::new(c.try_clone().unwrap());
                    let Ok(req) = read_request_with(&mut r, || ()) else { return };
                    if req.method != "POST" {
                        let _ = c.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        return;
                    }
                    s2.fetch_add(1, Ordering::Relaxed);
                    assert!(req.header("cookie").is_none() || name == "here");
                    let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n");
                    for i in 0..pieces {
                        let t = if i == 0 { format!("{name} got {}", req.json()["model"].as_str().unwrap_or("?")) } else { format!(" {i}") };
                        if write!(c, "{:x}\r\n{t}\r\n", t.len()).is_err() {
                            b2.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(if pieces > 10 { 30 } else { 1 }));
                    }
                    let _ = c.write_all(b"0\r\n\r\n");
                });
            }
        });
        (port, served, broke)
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    /// A tray's gateway with one model loaded or not, listening, with the module on and a door on loopback.
    fn tray(model: &str, ready: bool, server: u16) -> (Arc<Hub>, String) {
        let hub = Arc::new(test_hub(0));
        {
            let mut s = lock(&hub.settings);
            s.set_ext("two", true);
            s.set_ext("gateway", true);
            s.set_two_mode("both");
        }
        let m = |id: &str| TextModel { id: id.into(), label: id.into(), vram: 6.0, ram: 1.0, ram_all: 1.0, large: false, backend: "strata".into(), ctx: 8192, aliases: vec![], cost: Default::default() };
        *lock(&hub.text) = TextState { current: model.into(), port: server, engine: Engine::Llama, health: Some(if ready { Server::Ready } else { Server::Down }), models: vec![m(model)], ..Default::default() };
        listen(hub.clone(), free_port());
        assert!(wait_for(Duration::from_secs(3), || hub.port() != 0));
        let d = open_door(&hub, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let at = d.at.to_string();
        lock(&hub.two.doors).push(d);
        *lock(&hub.two.names) = vec![at.clone()];
        (hub, at)
    }

    fn chat(hub: &Hub, model: &str) -> (u16, String) {
        let b = json!({ "model": model, "messages": [] }).to_string();
        let (code, out) = fetch(hub.port(), "POST", "/v1/chat/completions", Some(b.as_bytes()), Duration::from_secs(20)).unwrap();
        (code, String::from_utf8_lossy(&out).to_string())
    }

    fn paired(a: &Arc<Hub>, b: &Arc<Hub>, b_at: &str) {
        b.two_invite();
        let code = b.two_view().code;
        a.two_join(b_at, &code).unwrap();
        assert!(wait_for(Duration::from_secs(3), || lock(&b.two.peer).is_some()));
    }

    #[test]
    fn pairing_needs_the_code_and_works_once() {
        let (a, a_at) = tray("m", true, 1);
        let (b, b_at) = tray("m", true, 1);
        assert!(a.two_join(&b_at, "0000-0000-0000-0000").is_err(), "no code is showing");
        b.two_invite();
        let code = b.two_view().code;
        assert!(a.two_join(&b_at, "0000-0000-0000-0000").unwrap_err().contains("code"));
        assert!(b.two_join(&b_at, &code).unwrap_err().contains("itself"));
        a.two_join(&b_at, &code.to_lowercase()).unwrap();
        assert!(wait_for(Duration::from_secs(3), || lock(&b.two.peer).is_some()));
        assert_eq!(lock(&a.two.peer).as_ref().unwrap().secret, lock(&b.two.peer).as_ref().unwrap().secret);
        assert_eq!(lock(&b.two.peer).as_ref().unwrap().addrs, [a_at]);
        assert!(b.two_view().code.is_empty() && a.two_join(&b_at, &code).is_err(), "used up");
        // guessing ends it
        b.two_invite();
        for _ in 0..TRIES {
            let _ = a.two_join(&b_at, "0000-0000-0000-0000");
        }
        assert!(wait_for(Duration::from_secs(3), || b.two_view().code.is_empty()));
        // ending it on one ends it on the other
        a.two_unpair().unwrap();
        assert!(wait_for(Duration::from_secs(3), || lock(&b.two.peer).is_none()));
    }

    #[test]
    fn the_pairing_is_kept_encrypted() {
        let file = std::env::temp_dir().join(format!("two-pcs-test-{}.json", std::process::id()));
        let t = Two::default();
        *lock(&t.file) = Some(file.clone());
        let secret = link::random();
        t.set_peer(Some(Peer { name: "Laptop".into(), addrs: vec!["laptop:8097".into()], secret })).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains(&base64(&secret)));
        let again = Two::default();
        again.load(file.clone());
        assert!(lock(&again.peer).as_ref().is_some_and(|p| p.secret == secret && p.name == "Laptop"));
        t.set_peer(None).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn a_request_goes_where_the_model_is_loaded_and_comes_back() {
        let (here, _, _) = model_server("here", 3);
        let (there, served, _) = model_server("there", 3);
        let (a, _) = tray("m", true, here);
        let (b, b_at) = tray("m", true, there);
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        assert!(a.two_view().reachable && a.two_view().shared == 1, "{:?}", a.two_view());
        // loaded on both: here
        assert_eq!(chat(&a, "m"), (200, "here got m 1 2".into()));
        // busy with something else here: there
        lock(&a.text).health = Some(Server::Unloaded);
        lock(&a.text).engine = Engine::Strata;
        assert_eq!(chat(&a, "m"), (200, "there got m 1 2".into()));
        assert_eq!(served.load(Ordering::Relaxed), 1);
        assert!(wait_for(Duration::from_secs(3), || lock(&a.two.out).is_empty() && lock(&b.two.guests).is_empty()));
        assert!(lock(&b.rt)["m"].by.keys().all(|k| is_guest(k)) && lock(&b.rt)["m"].inflight == 0);
        // somebody there starts to use it: no longer lent, and the request runs here after all
        assert_eq!(chat(&b, "m").1, "there got m 1 2");
        ask_status(&a, false);
        assert!(!lock(&a.two.there).free);
        lock(&a.text).health = Some(Server::Ready);
        assert_eq!(chat(&a, "m").1, "here got m 1 2");
    }

    #[test]
    fn it_says_no_at_the_last_moment_and_the_request_runs_here() {
        let (here, _, _) = model_server("here", 2);
        let (there, served, _) = model_server("there", 2);
        let (a, _) = tray("m", false, here);
        lock(&a.text).engine = Engine::Strata;
        lock(&a.text).health = Some(Server::Unloaded); // loads with the request
        let (b, b_at) = tray("m", true, there);
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        lock(&b.settings).two_lend = false; // after it said it was free
        assert_eq!(chat(&a, "m"), (200, "here got m 1".into()));
        assert_eq!(served.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_pc_can_only_lend_or_only_use() {
        let (here, _, _) = model_server("here", 2);
        let (there, served, _) = model_server("there", 2);
        let (a, a_at) = tray("small", true, here);
        let (b, b_at) = tray("big", true, there);
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        assert_eq!(chat(&a, "big"), (200, "there got big 1".into()));
        // server only: nothing of its own goes to the other PC, and that one's models aren't listed
        lock(&a.settings).set_two_mode("server");
        assert!(a.more().is_empty());
        assert_eq!(chat(&a, "big").1, "here got big 1", "an unknown name is the current model again");
        assert_eq!(served.load(Ordering::Relaxed), 1);
        assert!(lock(&a.settings).lends());
        // client only: says so to the other one, and still uses it
        lock(&a.settings).set_two_mode("client");
        assert!(a.at_work().unwrap_err().contains("isn't lending"));
        ask_status(&a, false);
        assert_eq!(chat(&a, "big"), (200, "there got big 1".into()));
        // both the same: nothing would ever happen, so it's said
        assert_eq!(a.two_view().error, "");
        lock(&b.settings).set_two_mode("client");
        ask_status(&a, false);
        assert!(a.two_view().error.contains("set to Client"), "{}", a.two_view().error);
        lock(&a.settings).set_two_mode("server");
        lock(&b.settings).set_two_mode("server");
        ask_status(&a, false);
        assert!(a.two_view().error.contains("both PCs are set to Server only"));
        let _ = a_at;
    }

    /// A voice model on `port`; its server counts as up, with nothing loaded.
    fn with_voice(hub: &Hub, id: &str, port: u16) {
        let mut s = lock(&hub.settings);
        s.set_ext("services", true);
        s.services = vec![Service { id: id.into(), kind: "voice".into(), backend: "breeze".into(), external: true, port, vram_gb: 8.0, ram_gb: 1.0, large: true, ..Default::default() }];
    }

    fn get(hub: &Hub, path: &str) -> (u16, Value) {
        let (code, out) = fetch(hub.port(), "GET", path, None, Duration::from_secs(20)).unwrap();
        (code, serde_json::from_slice(&out).unwrap_or(Value::Null))
    }

    fn speak(hub: &Hub, model: &str) -> (u16, String) {
        let b = json!({ "model": model, "input": "hello" }).to_string();
        let (code, out) = fetch(hub.port(), "POST", "/v1/audio/speech", Some(b.as_bytes()), Duration::from_secs(20)).unwrap();
        (code, String::from_utf8_lossy(&out).to_string())
    }

    #[test]
    fn speech_that_would_unload_a_model_goes_to_the_other_pc_if_the_user_wants() {
        let (here, _, _) = model_server("here", 2);
        let (there, _, _) = model_server("there", 2);
        let (a, _) = tray("big", true, here);
        let (b, b_at) = tray("other", false, 1);
        with_voice(&a, "breeze", 1);
        with_voice(&b, "breeze", there);
        paired(&a, &b, &b_at);
        lock(&a.settings).two_send = "busy".into(); // so only the setting can send it there
        ask_status(&a, false);
        // off, as it is at first: this PC would unload its model
        let (_, p) = get(&a, "/x/plan?model=breeze");
        assert!(p["on"].is_null() && p["would_unload"][0]["id"] == "big", "{p}");
        lock(&a.settings).two_keep = true;
        let (_, p) = get(&a, "/x/plan?model=breeze");
        assert!(p["on"].is_string() && p["can_load"] == true && p["would_unload"].as_array().unwrap().is_empty(), "{p}");
        let also = || a.models_json()["data"].as_array().unwrap().iter().find(|m| m["id"] == "breeze").unwrap()["also_on"].clone();
        assert!(also().is_string());
        assert!(a.models_json()["data"].as_array().unwrap().iter().filter(|m| m["kind"] == "text").all(|m| m.get("also_on").is_none()));
        lock(&a.settings).two_keep = false;
        assert!(also().is_null());
        lock(&a.settings).two_keep = true;
        lock(&a.text).health = Some(Server::Down);
        assert!(also().is_null(), "nothing here would be unloaded");
        lock(&a.text).health = Some(Server::Ready);
        // the app says it's working: that keeps chats here, not this
        lock(&a.sessions).insert("s".into(), Session { app: String::new(), until: Instant::now() + Duration::from_secs(60), pid: None, started: Instant::now() });
        let (code, said) = speak(&a, "breeze");
        assert!(code == 200 && said.starts_with("there got"), "{code} {said}");
        assert_eq!(lock(&a.text).health, Some(Server::Ready), "the model here stays loaded");
        // chat isn't touched by it, and neither is a PC that only serves
        assert_eq!(get(&a, "/x/plan?model=big").1["on"], Value::Null);
        lock(&a.settings).set_two_use(false);
        assert!(get(&a, "/x/plan?model=breeze").1["on"].is_null());
        lock(&a.settings).set_two_use(true);
        // the other PC can't take it now: as ever
        lock(&b.settings).two_paused = true;
        ask_status(&a, false);
        assert_eq!(get(&a, "/x/plan?model=breeze").1["would_unload"][0]["id"], "big");
    }

    #[test]
    fn a_voice_only_there_is_listed_if_the_user_wants() {
        let (there, _, _) = model_server("there", 2);
        let (a, _) = tray("big", true, 1);
        let (b, b_at) = tray("other", false, 1);
        with_voice(&b, "breeze", there);
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        let listed = |all: &str| get(&a, all).1["data"].as_array().unwrap().iter().find(|m| m["id"] == "breeze").cloned();
        assert!(listed("/v1/models?all=1").is_none());
        assert_eq!((speak(&a, "breeze").0, get(&a, "/x/plan?model=breeze").0), (503, 404));
        lock(&a.settings).two_keep = true;
        let m = listed("/v1/models?all=1").expect("listed");
        assert!(m["kind"] == "voice" && m["backend"] == "breeze" && m["on"].is_string() && m["available"] == true, "{m}");
        assert!(listed("/v1/models").is_none(), "that's for chat models");
        let v = get(&a, "/v1/audio/voices").1;
        assert!(v["models"][0]["id"] == "breeze" && v["models"][0]["default"] == false && v["models"][0]["on"].is_string(), "{v}");
        assert!(get(&a, "/x/plan?model=breeze").1["on"].is_string());
        assert_eq!(get(&a, "/x/info?model=breeze").1["kind"], "voice");
        let (code, said) = speak(&a, "breeze");
        assert!(code == 200 && said.starts_with("there got"), "{code} {said}");
        assert_eq!(speak(&a, "tts-1").0, 503, "it's never the default here");
    }

    #[test]
    fn server_only_keeps_who_goes_first() {
        let mut s = Settings::default();
        assert!(!s.two_turns(), "this PC first");
        s.set_two_use(false);
        assert_eq!((s.two_mode(), s.two_turns()), ("server", false));
        s.set_two_use(true);
        assert_eq!((s.two_mode(), s.two_turns()), ("both", false));
        s.set_two_mode("client");
        s.set_two_use(false);
        assert_eq!(s.two_mode(), "client", "a client always uses the other PC");
    }

    #[test]
    fn a_client_runs_nothing_itself() {
        let (here, mine, _) = model_server("here", 2);
        let (there, served, _) = model_server("there", 2);
        let (a, _) = tray("m", true, here); // loaded here, so both would keep it here
        let (b, b_at) = tray("m", true, there);
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        assert_eq!(chat(&a, "m"), (200, "here got m 1".into()));
        lock(&a.settings).set_two_mode("client");
        assert!(a.client());
        for name in ["m", "M", "gpt-4o", ""] {
            assert_eq!(chat(&a, name), (200, "there got m 1".into()), "{name}");
        }
        // Ollama's apps too
        let get = |path: &str| serde_json::from_slice::<Value>(&fetch(a.port(), "GET", path, None, Duration::from_secs(5)).unwrap().1).unwrap();
        assert_eq!(get("/api/tags")["models"][0]["name"], "m:latest");
        let list = get("/v1/models");
        assert_eq!((list["data"].as_array().unwrap().len(), &list["data"][0]["id"]), (1, &json!("m")));
        assert_eq!(get("/x/info?model=m")["on"], json!(a.two.peer_name()));
        let ollama = br#"{"model":"m:latest","messages":[{"role":"user","content":"hi"}]}"#;
        assert_eq!(fetch(a.port(), "POST", "/api/chat", Some(ollama), Duration::from_secs(20)).unwrap().0, 200);
        assert_eq!(served.load(Ordering::Relaxed), 5);
        // nothing loads here, for an app or by itself; by hand it does
        assert!(a.acquire("m", &Ask::from("chat"), &|| true).err().unwrap().contains("set to Client"));
        assert!(a.acquire("m", &Ask::user(), &|| true).is_ok());
        lock(&a.settings).set_default("m");
        lock(&a.text).health = Some(Server::Down);
        assert_eq!(a.may_come_back(&a.units()), None);
        // a model that's only here can't be used
        let extra = TextModel { id: "mine".into(), ..lock(&a.text).models[0].clone() };
        lock(&a.text).models.push(extra);
        let (code, said) = chat(&a, "mine");
        assert!(code == 404 && said.contains("isn't on"), "{code} {said}");
        assert_eq!(fetch(a.port(), "POST", "/x/load", Some(br#"{"model":"nobody"}"#), Duration::from_secs(5)).unwrap().0, 404);
        // the other PC is in use: the request waits there instead of running here
        drop(b.count("m", &Ask::from("chat")));
        lock(&b.rt).get_mut("m").unwrap().mine = Some(Instant::now() - FREE_AFTER + Duration::from_secs(3));
        let t = Instant::now();
        assert_eq!(chat(&a, "m"), (200, "there got m 1".into()));
        assert!(t.elapsed() > Duration::from_secs(2));
        // paused there, or gone: said at once
        lock(&b.settings).two_paused = true;
        let (code, said) = chat(&a, "m");
        assert!(code == 503 && said.contains("paused"), "{code} {said}");
        lock(&a.two.there).seen = None;
        let (code, said) = chat(&a, "m");
        assert!(code == 503 && said.contains("can't be reached"), "{code} {said}");
        assert_eq!((mine.load(Ordering::Relaxed), served.load(Ordering::Relaxed)), (1, 6));
        // unless it may run here meanwhile
        lock(&a.settings).two_fallback = true;
        lock(&a.text).health = Some(Server::Ready);
        assert_eq!(chat(&a, "m"), (200, "here got m 1".into()));
        lock(&a.settings).two_fallback = false;
        // told at once instead of waiting
        ask_status(&a, false);
        lock(&b.settings).two_paused = false;
        lock(&a.settings).two_wait = false;
        drop(b.count("m", &Ask::from("chat")));
        let (code, said) = chat(&a, "m");
        assert!(code == 503 && said.contains("in use"), "{code} {said}");
        // not paired with anyone: as any PC
        let _ = a.two.set_peer(None);
        assert!(!a.client());
    }

    #[test]
    fn a_server_sends_as_its_set() {
        let (here, _, _) = model_server("here", 2);
        let (there, _, _) = model_server("there", 2);
        let (a, _) = tray("m", true, here);
        let (b, b_at) = tray("m", true, there);
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        let to = |how: &str| { lock(&a.settings).two_send = how.into(); lock(&a.two.last).clear(); chat(&a, "m").1 };
        assert_eq!(to("sooner"), "here got m 1", "the same on both: here");
        assert_eq!(to("always"), "there got m 1");
        assert_eq!(to("busy"), "here got m 1");
        let g = a.count("m", &Ask::from("another"));
        assert_eq!(to("busy"), "there got m 1");
        drop(g);
        // the ways to it
        let ways = |lan, tailnet| { let mut s = lock(&a.settings); (s.two_lan, s.two_tailnet) = (lan, tailnet); drop(s); Ways::of(&a) };
        let (home, tail) = ("192.168.1.2".parse().unwrap(), "100.101.1.2".parse().unwrap());
        assert!(ways(true, true).may(home) && ways(false, true).may(tail) && !ways(false, true).may(home) && !ways(true, false).may(tail));
        let p = Peer { name: "x".into(), addrs: vec!["192.168.1.2:8097".into()], secret: lock(&a.two.peer).as_ref().unwrap().secret };
        assert!(reach(&p, None, ways(false, true)).err().unwrap().contains("local network is off"));
    }

    #[test]
    fn a_server_serves_like_any_app() {
        let (hub, _) = tray("m", true, 1);
        drop(hub.count("m", &Ask::from("chat")));
        lock(&hub.sessions).insert("s".into(), Session { app: "agent".into(), until: Instant::now() + Duration::from_secs(60), pid: None, started: Instant::now() });
        assert!(hub.at_work().is_err());
        lock(&hub.settings).set_two_mode("server");
        assert_eq!(hub.at_work(), Ok(()), "its own use doesn't keep the other PC out: they take turns");
        // the default model makes room, and comes back later
        let other = TextModel { id: "other".into(), large: true, ..lock(&hub.text).models[0].clone() };
        lock(&hub.text).models.push(other);
        lock(&hub.settings).set_default("m");
        assert!(hub.makes_room(&hub.units(), "other", None).is_ok());
        lock(&hub.settings).set_two_mode("both");
        assert!(hub.makes_room(&hub.units(), "other", None).unwrap_err().contains("kept loaded"));
        lock(&hub.settings).set_two_mode("server");
        lock(&hub.settings).two_paused = true;
        assert!(hub.at_work().unwrap_err().contains("paused"));
    }

    #[test]
    fn only_the_shared_models_can_be_seen_and_used() {
        let (there, served, broke) = model_server("there", 300);
        let (a, _) = tray("small", true, 1);
        let (b, b_at) = tray("big", true, there);
        paired(&a, &b, &b_at);
        lock(&b.settings).two_only = Some(vec!["something-else".into()]);
        ask_status(&a, false);
        assert!(a.more().is_empty(), "not even its name is told");
        // asked for all the same
        let peer = lock(&a.two.peer).clone().unwrap();
        let ask = || {
            let (_, mut r, mut w) = reach(&peer, None, Ways::ALL).unwrap();
            w.json(&json!({ "do": "run", "path": "/v1/chat/completions", "model": "big" })).unwrap();
            r.json(1000).unwrap()
        };
        let v = ask();
        assert!(v["ok"] == false && v["why"].as_str().unwrap().contains("doesn't share"), "{v}");
        assert_eq!(served.load(Ordering::Relaxed), 0);
        // shared, and taken off the list in the middle of an answer
        lock(&b.settings).two_only = None;
        ask_status(&a, false);
        let mut c = TcpStream::connect(("127.0.0.1", a.port())).unwrap();
        let body = r#"{"model":"big","messages":[]}"#;
        write!(c, "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        assert!(c.read(&mut [0u8; 2000]).unwrap() > 0);
        b.drop_unshared();
        assert_eq!(b.two_view().guest, "big", "still shared: goes on");
        lock(&b.settings).two_only = Some(vec![]);
        b.drop_unshared();
        assert!(wait_for(Duration::from_secs(3), || broke.load(Ordering::Relaxed) == 1));
    }

    #[test]
    fn all_none_and_picking_some() {
        let ids: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        let mut s = crate::config::Settings::default();
        let shared = |s: &crate::config::Settings| ids.iter().filter(|i| s.two_shares(i)).cloned().collect::<Vec<_>>().join("");
        assert_eq!(shared(&s), "abc", "all by default");
        assert!(s.two_shares("new"));
        s.two_choose("b", &ids);
        assert_eq!(shared(&s), "ac");
        assert!(!s.two_shares("new"), "a model added later isn't shared by itself once some are picked");
        s.two_choose("b", &ids);
        assert!(s.two_only.is_none(), "all of them again: that's All");
        s.two_choose("none", &ids);
        assert_eq!(shared(&s), "");
        s.two_choose("c", &ids);
        assert_eq!(shared(&s), "c");
        s.two_choose("all", &ids);
        assert_eq!(shared(&s), "abc");
    }

    #[test]
    fn paused_stops_the_other_pc_and_frees_the_card() {
        let (there, _, broke) = model_server("there", 300);
        let (a, _) = tray("small", true, 1);
        let (b, b_at) = tray("big", true, there);
        let unloads = Arc::new(AtomicUsize::new(0));
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        let mut c = TcpStream::connect(("127.0.0.1", a.port())).unwrap();
        let body = r#"{"model":"big","messages":[]}"#;
        write!(c, "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        assert!(c.read(&mut [0u8; 2000]).unwrap() > 0);
        lock(&b.settings).two_paused = true;
        assert!(b.at_work().unwrap_err().contains("paused"));
        // (the tray unloads llama.cpp's models: here that's this)
        let (h, n) = (b.clone(), unloads.clone());
        std::thread::spawn(move || {
            if wait_for(Duration::from_secs(5), || lock(&h.rt)["big"].evicting || lock(&h.rt)["big"].inflight == 0) {
                n.fetch_add(1, Ordering::Relaxed);
                lock(&h.text).health = Some(Server::Down);
            }
        });
        b.free_from_guest();
        assert!(wait_for(Duration::from_secs(3), || broke.load(Ordering::Relaxed) == 1), "its answer stopped");
        assert!(wait_for(Duration::from_secs(5), || !b.units_from(true).iter().any(|u| u.loaded)), "and the model went");
        // going on: lent again
        lock(&b.settings).two_paused = false;
        assert!(lock(&b.settings).lends());
    }

    #[test]
    fn pausing_leaves_a_model_someone_here_uses() {
        let (b, _) = tray("big", true, 1);
        let guest = guest_name("Laptop");
        drop(b.count("big", &Ask::from(&guest)));
        std::thread::sleep(Duration::from_millis(5));
        drop(b.count("big", &Ask::from("chat")));
        b.free_from_guest();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!lock(&b.rt)["big"].evicting && b.units_from(true).iter().any(|u| u.loaded), "used here after the other PC");
    }

    #[test]
    fn a_model_only_there_is_listed_and_answers() {
        let (here, _, _) = model_server("here", 2);
        let (there, _, _) = model_server("there", 2);
        let (a, _) = tray("small", true, here);
        let (b, b_at) = tray("big", true, there);
        assert_eq!(chat(&a, "big").1, "here got big 1", "an unknown name is the current model, as ever");
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        let list = a.models_json_for(false);
        let m = list["data"].as_array().unwrap().iter().find(|m| m["id"] == "big").unwrap();
        assert!(m["name"].as_str().unwrap().starts_with("big (on ") && m["on"].is_string());
        assert_eq!(chat(&a, "big"), (200, "there got big 1".into()));
        assert_eq!(chat(&a, "small").1, "here got small 1");
        // not lent: said plainly, and not answered by another model
        lock(&b.settings).two_lend = false;
        let (code, why) = chat(&a, "big");
        assert!(code == 503 && why.contains("isn't lending"), "{why}");
    }

    #[test]
    fn taken_back_in_the_middle_of_an_answer() {
        let (there, _, broke) = model_server("there", 300);
        let (a, _) = tray("small", true, 1);
        let (b, b_at) = tray("big", true, there);
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        let mut c = TcpStream::connect(("127.0.0.1", a.port())).unwrap();
        let body = r#"{"model":"big","messages":[]}"#;
        write!(c, "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nCookie: secret=1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut buf = [0u8; 2000];
        assert!(c.read(&mut buf).unwrap() > 0, "it began");
        assert_eq!(b.two_view().guest, "big");
        assert!(a.two_view().out.starts_with("big for"));
        let t = Instant::now();
        b.take_back();
        let mut rest = vec![];
        let _ = c.read_to_end(&mut rest);
        assert!(t.elapsed() < Duration::from_secs(3) && !rest.ends_with(b"0\r\n\r\n"), "cut, and not made to look finished");
        assert!(wait_for(Duration::from_secs(3), || broke.load(Ordering::Relaxed) == 1), "the model there stopped");
        assert!(wait_for(Duration::from_secs(3), || lock(&b.rt)["big"].inflight == 0));
    }

    #[test]
    fn an_app_that_leaves_stops_the_model_there() {
        let (there, _, broke) = model_server("there", 300);
        let (a, _) = tray("small", true, 1);
        let (b, b_at) = tray("big", true, there);
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        let mut c = TcpStream::connect(("127.0.0.1", a.port())).unwrap();
        let body = r#"{"model":"big","messages":[]}"#;
        write!(c, "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        assert!(c.read(&mut [0u8; 2000]).unwrap() > 0);
        drop(c);
        assert!(wait_for(Duration::from_secs(4), || broke.load(Ordering::Relaxed) == 1));
        assert!(wait_for(Duration::from_secs(4), || lock(&a.two.out).is_empty() && lock(&b.two.guests).is_empty()));
    }

    #[test]
    fn only_what_was_agreed_on() {
        let (there, served, _) = model_server("there", 2);
        let (a, _) = tray("small", true, 1);
        let (b, b_at) = tray("big", true, there);
        paired(&a, &b, &b_at);
        let peer = lock(&a.two.peer).clone().unwrap();
        // other paths of the gateway are out of reach, also for the paired PC
        for (path, model) in [("/x/unload", "big"), ("/v1/models", "big"), ("/comfy/prompt", "big"), ("/v1/chat/completions", "nothing")] {
            let (_, mut r, mut w) = reach(&peer, None, Ways::ALL).unwrap();
            w.json(&json!({ "do": "run", "path": path, "model": model })).unwrap();
            assert_eq!(r.json(1000).unwrap()["ok"], false, "{path} {model}");
        }
        // agreed on one thing, sent another
        for sent in ["POST /x/unload HTTP/1.1\r\nContent-Length: 15\r\n\r\n{\"model\":\"big\"}", "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 17\r\n\r\n{\"model\":\"other\"}"] {
            let (_, mut r, mut w) = reach(&peer, None, Ways::ALL).unwrap();
            w.json(&json!({ "do": "run", "path": "/v1/chat/completions", "model": "big" })).unwrap();
            assert_eq!(r.json(1000).unwrap()["ok"], true);
            w.write_all(sent.as_bytes()).unwrap();
            let mut out = vec![];
            let _ = r.read_to_end(&mut out);
            assert!(out.starts_with(b"HTTP/1.1 400"), "{}", String::from_utf8_lossy(&out));
        }
        assert_eq!(served.load(Ordering::Relaxed), 0);
        // an app here can't pass itself off as the other PC
        assert_eq!(plain_name("Laptop (other PC)".into()), "Laptop");
        assert!(!a.from_link(&Request { method: "GET".into(), target: "/".into(), headers: vec![(TOKEN.into(), "guess".into())], body: vec![] }));
    }

    #[test]
    fn not_lent_while_someone_here_needs_it() {
        let (hub, _) = tray("m", true, 1);
        assert_eq!(hub.at_work(), Ok(()));
        let g = hub.count("m", &Ask::from(&guest_name("Laptop")));
        assert_eq!(hub.at_work(), Ok(()), "the other PC's own use doesn't count");
        drop(g);
        lock(&hub.queue).push(Ticket { n: 1, app: "chat".into(), model: "m".into(), since: Instant::now(), ready: false, waits_for: vec![], pushed: false });
        assert!(hub.at_work().is_err(), "an app here waits");
        lock(&hub.queue).clear();
        drop(hub.count("m", &Ask::from("chat")));
        assert!(hub.at_work().is_err(), "used a moment ago");
        lock(&hub.rt).get_mut("m").unwrap().mine = Some(Instant::now() - FREE_AFTER);
        assert_eq!(hub.at_work(), Ok(()));
        // a game takes most of the card: a model that isn't loaded can't come in
        lock(&hub.text).health = Some(Server::Down);
        assert!(hub.makes_room(&hub.units(), "m", None).is_ok());
        *lock(&hub.gpu_now) = Some((8.0, 12.0, 0.0));
        assert!(hub.makes_room(&hub.units(), "m", None).unwrap_err().contains("another program"));
        *lock(&hub.gpu_now) = None;
        lock(&hub.settings).policy.insert("m".into(), "manual".into());
        assert!(hub.makes_room(&hub.units(), "m", None).is_err());
    }

    #[test]
    fn an_app_here_only_waits_for_the_answer_in_progress() {
        let (hub, _) = tray("m", true, 1);
        lock(&hub.settings).hold_secs = 60;
        let guest = guest_name("Laptop");
        let g = hub.count("m", &Ask::from(&guest));
        assert_eq!(hub.blockers(&["m".into()], "chat", Duration::ZERO), [guest]);
        drop(g);
        assert!(hub.blockers(&["m".into()], "chat", Duration::ZERO).is_empty(), "no hold for the other PC");
    }

    /// The link with a real llama-server: QWK_TWO_PORT is its port. Compares it with asking the server directly.
    #[test]
    #[ignore]
    fn a_real_model_over_the_link() {
        let port: u16 = std::env::var("QWK_TWO_PORT").unwrap().parse().unwrap();
        let (a, _) = tray("small", true, 1);
        let (b, b_at) = tray("big", true, port);
        paired(&a, &b, &b_at);
        ask_status(&a, false);
        let body = json!({ "model": "big", "stream": true, "max_tokens": 60, "temperature": 0, "cache_prompt": false, "messages": [{ "role": "user", "content": "Count from one to thirty in words." }] }).to_string();
        // (first word, all of it, pieces, text)
        let run = |port: u16| {
            let t = Instant::now();
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(c, "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            let (mut first, mut n, mut text) = (None, 0, String::new());
            for l in BufReader::new(c).lines().map_while(Result::ok) {
                let Some(v) = l.strip_prefix("data: ").and_then(|d| serde_json::from_str::<Value>(d).ok()) else { continue };
                let d = &v["choices"][0]["delta"];
                if let Some(x) = d["content"].as_str().or(d["reasoning_content"].as_str()).filter(|x| !x.is_empty()) {
                    first.get_or_insert(t.elapsed());
                    n += 1;
                    text += x;
                }
            }
            (first.unwrap_or_default(), t.elapsed(), n, text)
        };
        run(port); // (warmed up)
        let mut texts = vec![];
        for i in 0..4 {
            let (name, port) = if i % 2 == 0 { ("direct", port) } else { ("linked", a.port()) };
            let (first, all, n, text) = run(port);
            println!("{name}: first piece {} ms, all {} ms, {n} pieces, {:.1} a second", first.as_millis(), all.as_millis(), (n - 1) as f64 / (all - first).as_secs_f64());
            texts.push(text);
        }
        assert!(!texts[0].is_empty() && texts[0] == texts[1], "the same answer");
        println!("round trip {:?}", lock(&a.two.there).rtt);
    }
}
