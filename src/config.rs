//! Paths, saved settings, and the "start with Windows" entry.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
#[cfg(windows)]
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
#[cfg(windows)]
use windows_sys::Win32::System::Registry::*;

use crate::engine::{Engine, Own};
#[cfg(windows)]
use crate::win::wide;

/// No model chosen yet: the first one found is used.
pub const PRESET: &str = "";
#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const APPROVED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "QwkTray";
/// its name before it was renamed
#[cfg(windows)]
const OLD_RUN_VALUE: &str = "Qwen Tray";

impl Settings {
    /// What a state is called on screen: ready (model loaded), unloaded, loading, working (answering), down.
    pub fn status_word(&self, state: &str) -> String {
        if let Some(w) = self.status_words.get(state).filter(|w| !w.trim().is_empty()) {
            return w.chars().take(20).collect();
        }
        // `status_names`: the sets there were before each state had its own choice
        match (state, self.status_names.as_str()) {
            ("ready", "loaded") => "Loaded",
            ("ready", "idle") => "Active",
            ("ready", _) => "Online",
            ("unloaded", "loaded") => "Unloaded",
            ("unloaded", "idle") => "Idle",
            ("unloaded", _) => "Standby",
            ("loading", _) => "Loading",
            ("working", _) => "Working",
            (_, "loaded") => "Stopped",
            _ => "Offline",
        }
        .into()
    }

    /// Is this text model the default one?
    pub fn is_default(&self, id: &str) -> bool {
        self.policy.get(id).is_some_and(|p| p == "keep")
    }

    /// Make this text model the default one, in place of another ("": none).
    pub fn set_default(&mut self, id: &str) {
        let Settings { policy, services, .. } = self;
        policy.retain(|k, v| v != "keep" || services.iter().any(|s| s.id == *k));
        if !id.is_empty() {
            policy.insert(id.to_string(), "keep".into());
        }
    }

    /// What the default model does while no other is used. llama.cpp and Basalt have no server without a model, so no
    /// standby: theirs is offline.
    pub fn rest(&self, id: &str) -> Rest {
        match self.default_rest.as_str() {
            "standby" if !crate::engine::Engine::of(id).ends() => Rest::Standby,
            "standby" | "offline" => Rest::Offline,
            _ => Rest::Ready,
        }
    }

    /// The default model, and it stays loaded.
    pub fn stays(&self, id: &str) -> bool {
        self.is_default(id) && self.rest(id) == Rest::Ready
    }

    /// Minutes without requests before this text model unloads (0: never; None: its server's own rule).
    pub fn idle_min_of(&self, id: &str) -> Option<u32> {
        match self.idle_unload_min {
            _ if self.stays(id) => Some(0),
            // "never unload" is for the others: this one has a state to go back to
            Some(0) if self.is_default(id) => Some(self.default_back_min),
            m => m,
        }
    }

    /// What a model is called on screen: the user's name for it, else its id ("llama:" or "basalt:" dropped).
    pub fn model_label(&self, id: &str) -> String {
        match self.model_names.get(id) {
            Some(n) if !n.trim().is_empty() => n.clone(),
            _ => match self.services.iter().find(|v| v.id == id && !v.label.trim().is_empty()) {
                Some(v) => v.label.clone(),
                None => crate::engine::plain(id).to_string(),
            },
        }
    }
}

/// What the default text model does while no other is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rest {
    /// loaded
    Ready,
    /// its server is up, without the model
    Standby,
    /// nothing runs
    Offline,
}

pub struct Paths {
    pub exe: PathBuf,
    pub log_dir: PathBuf,
    pub settings: PathBuf,
    pub strata: PathBuf,
    pub opencode: PathBuf,
    /// Strata's launch config for the preset (the file `strata launch` writes and reads back next start)
    pub launch_cfg: PathBuf,
    pub port: u16,
    /// the Strata launch preset in use
    pub preset: String,
    /// QwkChat, when it sits next to the tray
    pub chat: PathBuf,
    /// set when the tray starts the model in use itself (preset "llama:<name>" or "basalt:<name>")
    pub own: Option<Own>,
}

impl Paths {
    pub fn discover() -> Self {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("QwkTray.exe"));
        let app_dir = exe.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        let (settings, log_dir, chat) = own_places(&app_dir);
        let _ = std::fs::create_dir_all(&log_dir);
        // not looked for here: see `look`
        let strata = crate::win::strata_data().unwrap_or_default().join("terminal").join("current").join("bin").join(if cfg!(windows) { "strata.cmd" } else { "strata" });
        let mut p = Self {
            settings,
            opencode: PathBuf::new(),
            exe,
            launch_cfg: PathBuf::new(),
            log_dir,
            strata,
            port: 8080,
            preset: String::new(),
            chat,
            own: None,
        };
        p.use_preset(PRESET);
        p
    }

    /// Find the programs the settings allow looking for (the first-run page asks).
    pub fn look(&mut self, s: &Settings) {
        if s.may_look(crate::setup::STRATA) {
            if let Some(p) = crate::setup::strata() {
                self.strata = p;
            }
        }
        self.opencode = if s.may_look(crate::setup::OPENCODE) { crate::setup::opencode() } else { PathBuf::new() };
    }

    /// Point at a model by its list name: a Strata preset, or one of the settings' own ("llama:<name>", "basalt:<name>").
    pub fn use_model(&mut self, name: &str, s: &Settings) {
        if let Some(m) = Own::find(name, s) {
            self.preset = name.to_string();
            self.port = m.port();
            self.own = Some(m);
            return;
        }
        self.use_preset(if Engine::of(name).ends() { PRESET } else { name });
        self.port = s.strata_port; // passed as --port at each start
    }

    /// Who runs the model in use.
    pub fn engine(&self) -> Engine {
        self.own.as_ref().map(Own::engine).unwrap_or_default()
    }

    /// Point at one of Strata's launch presets: its config file and port.
    pub fn use_preset(&mut self, name: &str) {
        self.own = None;
        self.launch_cfg = crate::win::strata_data().unwrap_or_default().join("launch").join(format!("{name}.json"));
        self.port = std::fs::read_to_string(&self.launch_cfg)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("port").and_then(|p| p.as_u64()))
            .map(|p| p as u16)
            .unwrap_or(8080);
        self.preset = name.to_string();
    }
}

/// The settings file, the folder for logs, and QwkChat: beside the tray on Windows.
#[cfg(windows)]
fn own_places(app_dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    // QwkChat, or by its name before it was renamed
    let chat = Some(app_dir.join("QwkChat.exe")).filter(|p| p.is_file()).unwrap_or_else(|| app_dir.join("QwenChat.exe"));
    (app_dir.join("tray-settings.json"), app_dir.join("logs"), chat)
}

/// The settings file, the folder for logs (both in the user's own folders on Linux), and QwkChat.
#[cfg(unix)]
fn own_places(app_dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    use crate::linux::dirs;
    let _ = std::fs::create_dir_all(dirs::config());
    let chat = ["qwkchat", "QwkChat"].map(|n| app_dir.join(n)).into_iter().find(|p| p.is_file()).or_else(|| find_on_path(&["qwkchat"]));
    (dirs::config().join("tray-settings.json"), dirs::state().join("logs"), chat.unwrap_or_else(|| app_dir.join("qwkchat")))
}

/// Model packs and add-ons are in this folder: the settings' on Windows, the one for programs' data on Linux.
pub fn beside(settings: &Path, name: &str) -> PathBuf {
    #[cfg(unix)]
    if settings.parent() == Some(crate::linux::dirs::config().as_path()) {
        return crate::linux::dirs::data().join(name);
    }
    settings.with_file_name(name)
}

pub const LLAMA_PREFIX: &str = "llama:";
pub const BASALT_PREFIX: &str = "basalt:";

/// A GGUF model run by llama.cpp's llama-server (Settings › General › llama.cpp models).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct LlamaModel {
    pub name: String,
    pub gguf: PathBuf,
    /// context in tokens
    pub ctx: u32,
    /// layers on the GPU (999: all)
    pub gpu_layers: i32,
    /// keep the MoE experts in RAM: how a big MoE model fits 12 GB
    pub cpu_moe: bool,
    /// with cpu_moe: how many layers' experts go to RAM (the first N, --n-cpu-moe); 0: all of them (--cpu-moe)
    pub cpu_moe_layers: u32,
    pub port: u16,
    /// anything else for llama-server, edited in tray-settings.json
    pub args: Vec<String>,
    /// its picture and sound file (--mmproj) while that's switched off: args has it otherwise
    pub mmproj_off: PathBuf,
    /// the model folder it was found in ("": added by hand); it follows that folder's rescans
    pub source: String,
}

impl Default for LlamaModel {
    fn default() -> Self {
        Self { name: String::new(), gguf: PathBuf::new(), ctx: 16384, gpu_layers: 999, cpu_moe: false, cpu_moe_layers: 0, port: 8081, args: vec![], mmproj_off: PathBuf::new(), source: String::new() }
    }
}

/// llama-server's switch for it.
const NO_OFFLOAD: &str = "--no-mmproj-offload";

impl LlamaModel {
    /// Where the file for pictures and sound is in its arguments.
    fn mmproj_at(&self) -> Option<usize> {
        self.args.iter().position(|a| a == "--mmproj" || a == "-mm").filter(|i| i + 1 < self.args.len())
    }

    /// The file it reads pictures and sound with, and whether it's on. None: it has none.
    pub fn senses(&self) -> Option<(PathBuf, bool)> {
        match self.mmproj_at() {
            Some(i) => Some((PathBuf::from(&self.args[i + 1]), true)),
            None => (!self.mmproj_off.as_os_str().is_empty()).then(|| (self.mmproj_off.clone(), false)),
        }
    }

    /// That file is kept in normal RAM and worked with on the CPU: slower with pictures and sound, more room on the GPU.
    pub fn senses_in_ram(&self) -> bool {
        self.args.iter().any(|a| a == NO_OFFLOAD)
    }

    pub fn set_senses_in_ram(&mut self, on: bool) {
        self.args.retain(|a| a != NO_OFFLOAD);
        if on {
            self.args.push(NO_OFFLOAD.into());
        }
    }

    /// Off: it only reads text, and the file's memory is free. The file is remembered for later.
    pub fn set_senses(&mut self, on: bool) {
        match self.mmproj_at() {
            Some(i) if !on => {
                self.mmproj_off = PathBuf::from(&self.args[i + 1]);
                self.args.drain(i..i + 2);
            }
            None if on && !self.mmproj_off.as_os_str().is_empty() => {
                let file = std::mem::take(&mut self.mmproj_off);
                self.args.extend(["--mmproj".to_string(), file.display().to_string()]);
            }
            _ => {}
        }
    }
}

/// A model in Basalt's own file format, run by Basalt (Settings › Models › Basalt).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct BasaltModel {
    pub name: String,
    pub file: PathBuf,
    /// context in tokens
    pub ctx: u32,
    pub port: u16,
    /// how the context is stored: "" (Basalt's default), "compact" (8 bits, about half the memory), or one of Basalt's
    /// own values for `kv`
    pub kv: String,
    /// which of its drafters writes ahead: "" (Basalt picks), dflash2, dmtp, mtp
    pub drafter: String,
    /// read pictures, when the file has the part for it
    pub vision: bool,
    /// more of Basalt's settings for this model, by their names there; edited in tray-settings.json
    pub options: serde_json::Map<String, serde_json::Value>,
}

impl Default for BasaltModel {
    fn default() -> Self {
        Self { name: String::new(), file: PathBuf::new(), ctx: 65536, port: 8110, kv: String::new(), drafter: String::new(), vision: false, options: Default::default() }
    }
}

/// A voice or image server the gateway starts, loads and unloads (Settings › Models › Voice / Image).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Service {
    /// what apps call it in "model": breeze, drama-3, comfyui
    pub id: String,
    /// shown name and a line about it (from the pack)
    pub label: String,
    pub description: String,
    /// voice | image | hearing (speech to text)
    pub kind: String,
    /// breeze (Breeze-TTS-2.cpp's breeze-server) | audiocpp (audio.cpp's audiocpp_server) | comfy (ComfyUI)
    pub backend: String,
    /// the server program (ComfyUI: its python.exe)
    pub exe: PathBuf,
    /// the model file (ComfyUI: its folder with main.py)
    pub model: PathBuf,
    pub port: u16,
    /// anything else for the server, edited in tray-settings.json
    pub args: Vec<String>,
    /// estimated memory once loaded, in GB
    pub vram_gb: f32,
    pub ram_gb: f32,
    /// large: loading it unloads everything else first
    pub large: bool,
    /// audio.cpp: the expert layers kept in RAM instead of VRAM (0-40)
    pub cpu_expert_layers: u32,
    /// audio.cpp: the model's family (parakeet_tdt, nemotron_asr; empty: fish_drama3)
    pub family: String,
    /// an app of the user's, reached at its port (see image_apps.rs)
    pub external: bool,
    /// external: the file that starts it (.bat, .cmd or .exe), if the user picked one. Then the tray starts it when
    /// it's needed, and closes what it started. Without one, the user starts and closes it.
    pub start_file: PathBuf,
}

impl Default for Service {
    fn default() -> Self {
        Self { id: String::new(), label: String::new(), description: String::new(), kind: "voice".into(), backend: String::new(), exe: PathBuf::new(), model: PathBuf::new(), port: 0,
               args: vec![], vram_gb: 4.0, ram_gb: 1.0, large: false, cpu_expert_layers: 0, family: String::new(), external: false, start_file: PathBuf::new() }
    }
}

impl Service {
    /// Its program and model are where the settings say.
    pub fn available(&self) -> bool {
        self.external || (crate::files::is_file(&self.exe) && crate::files::exists(&self.model))
    }

    /// It runs on the CPU (an audio.cpp model whose pack says it takes no VRAM): the GPU's rules don't apply to it.
    pub fn on_cpu(&self) -> bool {
        self.backend == "audiocpp" && self.vram_gb < 0.05
    }

    /// The app the tray may start itself.
    pub fn startable(&self) -> bool {
        self.external && crate::files::is_file(&self.start_file)
    }

    /// Its server doesn't say whether a model is in memory: the gateway keeps track.
    pub fn untold(&self) -> bool {
        matches!(self.backend.as_str(), "comfy" | "openai-image")
    }
}

/// The voice and image servers the tray knows from the start, on Linux: in ~/AI, and ComfyUI in the home folder. Each shows
/// up once its files exist.
#[cfg(unix)]
pub fn default_services() -> Vec<Service> {
    let (home, comfy) = (crate::win::home(), crate::win::home().join("ComfyUI"));
    let ai = home.join("AI");
    let python = ["venv", ".venv"].map(|v| comfy.join(v).join("bin").join("python"));
    vec![
        Service {
            id: "breeze".into(), kind: "voice".into(), backend: "breeze".into(),
            label: "Breeze".into(), description: "Fast English and Mandarin speech (Breeze-TTS-2.cpp)".into(),
            exe: ai.join("breeze-tts/breeze-server"),
            model: ai.join("breeze-tts/breeze-tts-2-q8_0.gguf"),
            port: 8092, vram_gb: 4.5, ram_gb: 1.5, ..Default::default()
        },
        Service {
            id: "drama-3".into(), kind: "voice".into(), backend: "audiocpp".into(),
            label: "Drama 3".into(), description: "Expressive multi-speaker speech (Fish Audio Drama 3, audio.cpp)".into(),
            exe: ai.join("audio.cpp/audiocpp_server"),
            model: ai.join("drama-3/drama-3-backbone-4bit-experts-Q4_K_S.gguf"),
            port: 8094, vram_gb: 9.0, ram_gb: 13.0, large: true, cpu_expert_layers: 32, ..Default::default()
        },
        Service {
            id: "comfyui".into(), kind: "image".into(), backend: "comfy".into(),
            label: "ComfyUI".into(), description: "Images from ComfyUI workflows (~/ComfyUI)".into(),
            exe: python.iter().find(|p| p.is_file()).unwrap_or(&python[0]).clone(),
            model: comfy,
            port: 8188, vram_gb: 8.0, ram_gb: 6.0, large: true, ..Default::default()
        },
    ]
}

/// The voice and image servers the tray knows from the start (C:\AI and Comfy Desktop's install); each shows up once its files exist.
#[cfg(windows)]
pub fn default_services() -> Vec<Service> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default());
    let comfy = local.join(r"Comfy-Desktop\ComfyUI-Installs\ComfyUI");
    // Comfy Desktop's environment (with PyTorch) is the .venv inside its ComfyUI folder
    let comfy_py = comfy.join(r"ComfyUI\.venv\Scripts\python.exe");
    vec![
        Service {
            id: "breeze".into(), kind: "voice".into(), backend: "breeze".into(),
            label: "Breeze".into(), description: "Fast English and Mandarin speech (Breeze-TTS-2.cpp)".into(),
            exe: PathBuf::from(r"C:\AI\breeze-tts\breeze-server.exe"),
            model: PathBuf::from(r"C:\AI\breeze-tts\breeze-tts-2-q8_0.gguf"),
            port: 8092, vram_gb: 4.5, ram_gb: 1.5, ..Default::default()
        },
        Service {
            id: "drama-3".into(), kind: "voice".into(), backend: "audiocpp".into(),
            label: "Drama 3".into(), description: "Expressive multi-speaker speech (Fish Audio Drama 3, audio.cpp)".into(),
            exe: PathBuf::from(r"C:\AI\audio.cpp\audiocpp_server.exe"),
            model: PathBuf::from(r"C:\AI\drama-3\drama-3-backbone-4bit-experts-Q4_K_S.gguf"),
            port: 8094, vram_gb: 9.0, ram_gb: 13.0, large: true, cpu_expert_layers: 32, ..Default::default()
        },
        Service {
            id: "comfyui".into(), kind: "image".into(), backend: "comfy".into(),
            label: "ComfyUI".into(), description: "Images from ComfyUI workflows (Comfy Desktop's install)".into(),
            exe: comfy_py,
            model: comfy.join("ComfyUI"),
            port: 8188, vram_gb: 8.0, ram_gb: 6.0, large: true, ..Default::default()
        },
    ]
}

/// A launch preset Strata knows (strata launch --list-presets).
#[derive(Clone, Debug, PartialEq)]
pub struct Preset {
    pub name: String,
    pub detail: String,
    /// the context it starts with, in tokens
    pub ctx: Option<u32>,
}

pub fn list_presets(strata: &Path) -> Vec<Preset> {
    use crate::win::CommandExt;
    let out = crate::win::script(strata)
        .args(["launch", "--list-presets", "--output", "json"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output();
    let Ok(out) = out else { return vec![] };
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(start) = text.find('{') else { return vec![] };
    let v: serde_json::Value = serde_json::from_str(&text[start..]).unwrap_or_default();
    v["presets"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| {
                    let name = p["name"].as_str()?.to_string();
                    let family = p["family"].as_str().unwrap_or("");
                    let model = p["model"].as_str().unwrap_or("");
                    let ctx = p["context"].as_u64().map(|c| c as u32);
                    Some(Preset { name, detail: format!("{family} {model}").trim().to_string(), ctx })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| names.iter().map(|n| dir.join(n)).find(|p| p.is_file()))
}

/// What the panel can show: key, name, can be a bar, the item's own option (shown as a small switch; "" = none).
pub struct ItemKind {
    pub key: &'static str,
    pub label: &'static str,
    pub can_bar: bool,
    pub sub: &'static str,
    pub sub_default: bool,
}

pub const ITEMS: [ItemKind; 15] = [
    ItemKind { key: "vram", label: "VRAM", can_bar: true, sub: "Size", sub_default: true },
    ItemKind { key: "ram", label: "RAM", can_bar: true, sub: "Size", sub_default: true },
    ItemKind { key: "context", label: "Context", can_bar: true, sub: "Size", sub_default: true },
    ItemKind { key: "gpu", label: "GPU load", can_bar: true, sub: "", sub_default: false },
    ItemKind { key: "cache", label: "Expert cache", can_bar: true, sub: "", sub_default: false },
    ItemKind { key: "shared", label: "GPU shared", can_bar: true, sub: "", sub_default: false },
    ItemKind { key: "speed", label: "Speed", can_bar: false, sub: "Trend", sub_default: true },
    ItemKind { key: "perf", label: "Performance", can_bar: true, sub: "tok/s", sub_default: false },
    ItemKind { key: "temp", label: "GPU temp", can_bar: false, sub: "°F", sub_default: false },
    ItemKind { key: "hotspot", label: "GPU hotspot", can_bar: false, sub: "°F", sub_default: false },
    ItemKind { key: "cpu", label: "CPU load", can_bar: true, sub: "", sub_default: false },
    ItemKind { key: "cputemp", label: "CPU temp", can_bar: false, sub: "°F", sub_default: false },
    ItemKind { key: "last", label: "Last request", can_bar: false, sub: "Clock", sub_default: false },
    ItemKind { key: "requests", label: "Requests", can_bar: false, sub: "", sub_default: false },
    ItemKind { key: "uptime", label: "Uptime", can_bar: false, sub: "", sub_default: false },
];

pub fn kind(key: &str) -> Option<&'static ItemKind> {
    ITEMS.iter().find(|k| k.key == key)
}

/// At most this many numbers, and bars besides the main one.
pub const MAX_NUMBERS: usize = 6;
pub const MAX_SMALL_BARS: usize = 3;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PanelItem {
    pub key: String,
    /// shown as a bar (else as a number tile)
    pub bar: bool,
    /// the item's own option (ItemKind::sub)
    pub sub: bool,
    /// the reading shown in its place while it has nothing to show ("": none)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub other: String,
}

impl PanelItem {
    pub fn new(key: &str, bar: bool) -> Self {
        PanelItem { key: key.into(), bar, sub: kind(key).map(|k| k.sub_default).unwrap_or(false), other: String::new() }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Settings {
    pub open_opencode_after_start: bool,
    pub notifications: bool,
    /// When the tray starts with Windows, start Qwen's server (how: see load_on_start).
    pub start_qwen_at_signin: bool,
    /// Load the model as part of every start. Off (default): Qwen starts unloaded and the first request loads it.
    pub load_on_start: bool,
    /// Strata unloads the model after this many minutes without requests (0: never), passed at each start.
    /// None: not chosen here, so Strata's own setting (idle_unload_s in its launch config) stays as it is.
    pub idle_unload_min: Option<u32>,
    /// What the panel shows, in order. With bar_style "main" the first bar is the big one.
    pub items: Vec<PanelItem>,
    /// main: one big bar and up to 3 small ones; bars: up to 3 small bars
    pub bar_style: String,
    /// how the small bars sit: stack (one per line), row (side by side), pie (rings side by side)
    pub small_style: String,
    /// the bars show the models' part in a colour of its own, apart from everything else's
    pub bar_split: bool,
    /// with the panel kept open: a − button shrinks it to a small widget in the same spot
    pub mini_widget: bool,
    /// what the widget shows (at most 2): see MINI_KEYS
    pub mini_stats: Vec<String>,
    /// the widget's shape: row (logo, status and readings in a line), square (stacked), icon (the logo and dot only)
    pub mini_shape: String,
    /// how the widget shows readings that have a size (VRAM, RAM, context…): text, bar or pie; the rest stay text
    pub mini_form: String,
    /// the widget's logo, like the tray icon: dot (the logo with a status dot), color (the logo takes the status colour), pie
    pub mini_logo: String,
    /// with the widget on: clicking away from the panel shrinks it to the widget instead of leaving it open
    pub mini_on_blur: bool,
    /// the two buttons at the bottom of the panel (0 to 2): web, restart, chat, opencode, copy, logs;
    /// the ones not chosen are in the ☰ menu
    pub buttons: Vec<String>,
    /// the words for the states, by state (see `status_word`)
    pub status_words: BTreeMap<String, String>,
    /// the sets of words there were before: online, loaded, idle
    pub status_names: String,
    /// the Strata launch preset the tray starts (None: the one it was built for)
    pub preset: Option<String>,
    /// (from 1.0's first build: a plain list of keys; turned into `items` on load)
    #[serde(skip_serializing)]
    pub pins: Option<Vec<String>>,
    pub close_on_blur: bool,
    pub movable: bool,
    /// Where the panel was dragged to (physical pixels), when movable.
    pub panel_pos: Option<(i32, i32)>,
    /// The folder a file was last picked in: the next file dialog opens there
    pub pick_dir: PathBuf,
    /// dot | color | pie
    pub icon_style: String,
    /// What the pie icon fills with: vram | ram | context
    pub pie_metric: String,
    pub memory_alert: bool,
    pub memory_alert_pct: u32,
    pub slowdown_alert: bool,
    /// The thinking level every app gets when it names none: off | low | high (None: Strata's own, High for Qwen4).
    /// Max (xhigh) can't be a server-wide default in Strata 0.1.83, so it's per chat only.
    pub thinking: Option<String>,
    /// The most tokens a request may think when it sets no cap itself (0: no cap).
    pub thinking_cap: u32,
    /// GGUF models run with llama.cpp, listed after Strata's presets
    pub llama_models: Vec<LlamaModel>,
    /// the "Model folders" module: folders whose GGUF models are used in place (Jan's, or any)
    pub model_folders: Vec<PathBuf>,
    /// model files from those folders that were removed in the tray: a rescan leaves them out
    pub folder_skip: Vec<PathBuf>,
    /// where llama-server.exe is
    pub llama_dir: PathBuf,
    /// models run with Basalt, listed after those; and Basalt's folder (the one with `bin` and `serve` in it)
    pub basalt_models: Vec<BasaltModel>,
    pub basalt_dir: PathBuf,
    /// where Settings › Installs puts what it downloads, a folder each
    pub models_dir: PathBuf,
    /// downloads that were started and aren't finished
    pub get_unfinished: Vec<crate::get::Plan>,
    /// names the user gave models (model id -> shown name); the id stays what Strata / llama.cpp know it by
    pub model_names: BTreeMap<String, String>,
    /// models left out of the panel's model list (Settings › Models still lists them)
    pub hidden_models: Vec<String>,
    /// the model menu: models pinned above the folders, in this order
    pub pinned_models: Vec<String>,
    /// the model menu: models moved into another folder (model id -> folder); the rest sit in Strata, llama.cpp,
    /// or the model folder they came from
    pub menu_folder_of: BTreeMap<String, String>,
    /// the model menu's folders in the user's order, empty ones included
    pub menu_folders: Vec<String>,
    /// context picked here for a Strata preset: passed as --context at its next start (Strata then keeps it in the preset)
    pub model_ctx: BTreeMap<String, u32>,
    /// how fast each model answered with an 8K context (speedtest.rs)
    pub speed_tests: BTreeMap<String, crate::speedtest::Tested>,
    /// share the running model's API with your Tailscale devices (tailscale serve) / with the local network (off by default)
    pub share_tailnet: bool,
    /// the port Strata serves on, passed as --port at each start (llama.cpp models have their own)
    pub strata_port: u16,
    pub share_lan: bool,
    /// Multi-device sharing (partner.rs): lend this PC's card to the paired one (paused: not for now), use that one's, reach each other over Tailscale too, the port for it,
    /// and the one Tailscale passes on now
    pub two_lend: bool,
    pub two_paused: bool,
    pub two_use: bool,
    /// the models the other PC may use, by id (None: all, new ones too)
    pub two_only: Option<Vec<String>>,
    /// reach each other over Tailscale / over the local network
    pub two_tailnet: bool,
    pub two_lan: bool,
    /// a server: who goes first here | turns ("": turns while it only serves, else this PC)
    pub two_first: String,
    /// this PC first: the card is lent once nobody here used a model for this many minutes
    pub two_quiet_min: u32,
    /// a server that uses the other PC too sends a request there: sooner (when it's done sooner there) | busy (when this
    /// PC is busy) | always (whenever that one can)
    pub two_send: String,
    /// a server that uses the other PC too: a picture or speech that would unload a model here is made there, if that PC can,
    /// and its voice and image models are listed here
    pub two_keep: bool,
    /// a client: wait while the other PC is busy (else the app is told), and run requests here while it can't be reached
    pub two_wait: bool,
    pub two_fallback: bool,
    pub two_port: u16,
    pub two_served: Option<u16>,
    /// ports the tray asked Tailscale to forward, so it can take them back (Tailscale keeps them across restarts)
    pub tailnet_served: Vec<u16>,
    /// Set once the tray has added itself to startup, so turning it off (here or in Task Manager) sticks.
    pub autostart_registered: bool,
    /// the first-run page was finished or skipped
    pub setup_done: bool,
    /// what the app may look for on its own (see setup.rs); None: a setup from before that page, which finds everything
    pub look_for: Option<Vec<String>>,
    /// saved setups per model (see setups.rs)
    pub setups: BTreeMap<String, Vec<crate::setups::Setup>>,
    /// how long starting and loading each model took ("loading|model" -> seconds), for the progress bar
    pub load_secs: BTreeMap<String, f32>,
    /// how fast each model's last answer was (tok/s), to show while it isn't loaded
    pub last_speeds: BTreeMap<String, f64>,
    /// the gateway: one 127.0.0.1 port for every model (text, voice, image); 0 turns it off
    pub gateway_port: u16,
    /// answer on Ollama's usual port too (None: yes, unless Ollama itself is installed)
    pub ollama: Option<bool>,
    /// when apps want different models: a model used in the last this-many seconds isn't swapped out
    /// for another app's request (that request waits its turn, up to twice this, at least a minute); 0 swaps right away
    pub hold_secs: u32,
    /// one app at a time: a model an app is using is never pushed out by another until it's done (see turns.rs)
    pub one_app: bool,
    /// apps may load a model with another context than it's set to
    pub apps_ctx: bool,
    /// apps may see which other apps use the models, and when
    pub share_usage: bool,
    /// the image app used when a request doesn't name one ("": the first)
    pub default_image: String,
    /// voice and image servers, from the model packs in the extensions folder (not saved here)
    #[serde(skip)]
    pub services: Vec<Service>,
    /// (before packs: the servers were kept in this file; moved into packs on load)
    #[serde(rename = "services", default, skip_serializing)]
    pub legacy_services: Option<Vec<Service>>,
    /// where the model packs are: the extensions folder next to the settings
    #[serde(skip)]
    pub packs_dir: PathBuf,
    /// save nothing: the file there can't be read, and couldn't be copied
    #[serde(skip)]
    pub hold: bool,
    /// optional modules: llama, basalt, folders, gateway, services, mcp, sharing, hotspot, two (None: not chosen yet)
    pub extensions: Option<BTreeMap<String, bool>>,
    /// add-ons that were turned on, by their folder's name (addons.rs)
    pub addons: BTreeMap<String, crate::addons::Grant>,
    /// per model id (text or service): auto (load on request, unload when idle or for another model) | keep | manual.
    /// "keep" on a text model makes it the default one (one at most): it comes back after others (`default_rest`).
    pub policy: BTreeMap<String, String>,
    /// what the default text model does while no other is used: ready (loaded) | standby | offline
    pub default_rest: String,
    /// the lists of chat models: "" as added | name | size | context | speed, with "-" before it the other way around
    pub model_sort: String,
    /// the default text model comes back after this many minutes without use of another model
    pub default_back_min: u32,
    /// per model id: minutes without requests before an auto model unloads (0: never); unset: 10
    pub idle_min: BTreeMap<String, u32>,
    /// per text model id: the "large" mark (loading it clears everything else); unset: from its size
    pub large: BTreeMap<String, bool>,
    /// the ComfyUI workflow /v1/images/generations fills (a file in comfy_workflows, without .json)
    pub comfy_workflow: String,
    pub comfy_workflows: PathBuf,
    /// what the MCP tool gives Claude for a picture: image (the picture itself) | path (only where it's saved)
    pub mcp_images: String,
    /// Claude (MCP) may use the local models at all (off by default)
    pub mcp_enabled: bool,
    /// the models Claude may use through MCP (ids)
    pub mcp_models: Vec<String>,
    /// the voice model apps and Claude get when they name none
    pub default_voice: String,
    /// where speech and pictures made through the tray are saved (Speech and Images inside)
    pub output_dir: PathBuf,
}

/// Where made speech and pictures go. Installs that already have the older "QuickLoader" folder keep using it.
fn default_output_dir() -> PathBuf {
    let home = crate::win::home();
    let old = home.join("QuickLoader");
    if old.is_dir() { old } else { home.join("QwkTray") }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            // a fresh install starts with the setup chosen on 2026-12-18
            open_opencode_after_start: false,
            notifications: true,
            start_qwen_at_signin: true,
            load_on_start: false,
            idle_unload_min: Some(5),
            items: vec![
                PanelItem::new("vram", true),
                PanelItem::new("ram", true),
                PanelItem::new("speed", false),
                PanelItem::new("requests", false),
                PanelItem::new("temp", false),
                PanelItem::new("cache", false),
                PanelItem::new("last", false),
                PanelItem::new("context", true),
                PanelItem::new("uptime", false),
            ],
            bar_style: "main".into(),
            small_style: "row".into(),
            bar_split: false,
            mini_widget: true,
            mini_stats: vec!["status".into()],
            mini_shape: "row".into(),
            mini_form: "text".into(),
            mini_logo: "dot".into(),
            mini_on_blur: false,
            buttons: vec!["web".into(), "restart".into()],
            status_words: BTreeMap::new(),
            status_names: "online".into(),
            preset: None,
            pins: None,
            close_on_blur: false,
            movable: true,
            panel_pos: None,
            pick_dir: PathBuf::new(),
            icon_style: "dot".into(),
            pie_metric: "vram".into(),
            memory_alert: true,
            memory_alert_pct: 90,
            slowdown_alert: true,
            autostart_registered: false,
            setup_done: false,
            look_for: None,
            setups: BTreeMap::new(),
            load_secs: BTreeMap::new(),
            last_speeds: BTreeMap::new(),
            thinking: None,
            thinking_cap: 0,
            llama_models: vec![],
            model_folders: vec![],
            folder_skip: vec![],
            llama_dir: if cfg!(windows) { PathBuf::from(r"C:\llama.cpp") } else { crate::win::home().join("llama.cpp") },
            basalt_models: vec![],
            basalt_dir: PathBuf::new(),
            models_dir: crate::win::home().join("QwkTray").join("Models"),
            get_unfinished: vec![],
            model_names: BTreeMap::new(),
            hidden_models: vec![],
            pinned_models: vec![],
            menu_folder_of: BTreeMap::new(),
            menu_folders: vec![],
            model_ctx: BTreeMap::new(),
            speed_tests: BTreeMap::new(),
            share_tailnet: false,
            strata_port: 8080,
            share_lan: false,
            two_lend: true,
            two_paused: false,
            two_use: true,
            two_only: None,
            two_tailnet: true,
            two_lan: true,
            two_first: String::new(),
            two_quiet_min: 1,
            two_send: "sooner".into(),
            two_keep: false,
            two_wait: true,
            two_fallback: false,
            two_port: crate::gateway::partner::PORT,
            two_served: None,
            tailnet_served: vec![],
            gateway_port: 8090,
            ollama: None,
            hold_secs: 5,
            one_app: false,
            apps_ctx: true,
            share_usage: true,
            default_image: String::new(),
            services: vec![],
            legacy_services: None,
            packs_dir: PathBuf::new(),
            hold: false,
            extensions: None,
            addons: BTreeMap::new(),
            policy: BTreeMap::new(),
            default_back_min: 5,
            default_rest: "ready".into(),
            model_sort: String::new(),
            idle_min: BTreeMap::new(),
            large: BTreeMap::new(),
            comfy_workflow: "default".into(),
            comfy_workflows: if cfg!(windows) { PathBuf::from(r"C:\AI\comfy-workflows") } else { crate::win::home().join("AI").join("comfy-workflows") },
            mcp_images: "image".into(),
            mcp_enabled: false,
            mcp_models: vec!["breeze".into(), "drama-3".into(), "comfyui".into()],
            default_voice: "breeze".into(),
            output_dir: default_output_dir(),
        }
    }
}

impl Settings {
    /// An optional module is on (Settings › Extensions).
    pub fn ext(&self, key: &str) -> bool {
        self.extensions.as_ref().and_then(|m| m.get(key)).copied().unwrap_or(false)
    }

    /// Should the gateway answer on Ollama's port? Not by itself where Ollama is installed: the port is its own there.
    pub fn as_ollama(&self) -> bool {
        self.ollama.unwrap_or_else(|| {
            #[cfg(unix)]
            return find_on_path(&["ollama"]).is_none();
            #[cfg(windows)]
            let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default());
            #[cfg(windows)]
            !crate::files::is_file(&local.join(r"Programs\Ollama\ollama.exe"))
        })
    }

    /// The llama.cpp models in use: none with the llama.cpp module off, and those from model folders only with
    /// that module on too.
    pub fn llama_shown(&self) -> impl Iterator<Item = &LlamaModel> {
        let llama = self.ext("llama");
        let folders = self.ext("folders");
        self.llama_models.iter().filter(move |m| llama && (m.source.is_empty() || folders))
    }

    /// The Basalt models in use: none with that module off.
    pub fn basalt_shown(&self) -> impl Iterator<Item = &BasaltModel> {
        let on = self.ext("basalt");
        self.basalt_models.iter().filter(move |_| on)
    }

    /// A port no model has yet, from `from` on.
    pub fn free_port(&self, from: u16) -> u16 {
        let taken = |p: u16| {
            self.llama_models.iter().any(|m| m.port == p) || self.basalt_models.iter().any(|m| m.port == p) || self.services.iter().any(|v| v.port == p)
                || [self.strata_port, self.gateway_port, self.two_port].contains(&p)
        };
        (from..).find(|p| !taken(*p)).unwrap_or(from)
    }

    pub fn set_ext(&mut self, key: &str, on: bool) {
        self.extensions.get_or_insert_with(BTreeMap::new).insert(key.to_string(), on);
    }

    /// Whether an item or widget reading is shown: the GPU hotspot one needs its module on.
    pub fn shows(&self, key: &str) -> bool {
        key != "hotspot" || self.ext("hotspot")
    }

    /// What to show in a reading's place while it has nothing to show. Not something the panel shows anyway, and a
    /// bar's has to be one that can be a bar.
    pub fn other_for(&self, item: &PanelItem) -> Option<&'static ItemKind> {
        self.others_for(item).into_iter().find(|k| k.key == item.other)
    }

    /// Everything that could be shown in a reading's place.
    pub fn others_for(&self, item: &PanelItem) -> Vec<&'static ItemKind> {
        let taken = |key: &str| self.items.iter().any(|i| self.shows(&i.key) && (i.key == key || (i.key != item.key && i.other == key)));
        ITEMS.iter().filter(|k| self.shows(k.key) && !taken(k.key) && (k.can_bar || !item.bar)).collect()
    }

    /// The other PC may use this one's card now, as far as the settings go.
    pub fn lends(&self) -> bool {
        self.two_lend && !self.two_paused
    }

    /// The other PC may use this model.
    pub fn two_shares(&self, id: &str) -> bool {
        self.two_only.as_ref().is_none_or(|l| l.iter().any(|m| m == id))
    }

    /// Settings › Multi-device › Models it can use: "all", "none", or one model's id to switch. `ids`: every model here.
    /// Once some are picked, a model added later isn't shared until it's picked too.
    pub fn two_choose(&mut self, what: &str, ids: &[String]) {
        self.two_only = match what {
            "all" => None,
            "none" => Some(vec![]),
            id => {
                let on = !self.two_shares(id);
                let l: Vec<String> = ids.iter().filter(|m| if m.as_str() == id { on } else { self.two_shares(m) }).cloned().collect();
                (l.len() < ids.len()).then_some(l)
            }
        };
    }

    /// The other PC's requests take turns with those of the apps here; else this PC goes first.
    pub fn two_turns(&self) -> bool {
        match self.two_first.as_str() {
            "turns" => true,
            "here" => false,
            _ => !self.two_use,
        }
    }

    /// This PC's part in multi-device sharing: server (only lends its card), client (only uses the other one), both (a
    /// server that uses the other one too).
    pub fn two_mode(&self) -> &'static str {
        match (self.two_lend, self.two_use) {
            (true, false) => "server",
            (false, true) => "client",
            _ => "both",
        }
    }

    pub fn set_two_mode(&mut self, mode: &str) {
        (self.two_lend, self.two_use) = (mode != "client", mode != "server");
        self.two_paused = false;
    }

    /// Server only, or not (a client always uses the other PC). Who goes first here stays as it was.
    pub fn set_two_use(&mut self, on: bool) {
        self.two_first = if self.two_turns() { "turns" } else { "here" }.into();
        self.two_use = on || !self.two_lend;
    }

    /// Remember how fast a model's last answer was. True when that's news (to the whole tok/s).
    pub fn learn_speed(&mut self, id: &str, tok_s: f64) -> bool {
        let old = self.last_speeds.insert(id.to_string(), tok_s);
        old.map(f64::round) != Some(tok_s.round())
    }

    /// The settings in a file; Err says why they can't be read. (Notepad and PowerShell may put a mark at the start.)
    fn read(path: &Path) -> Result<Settings, String> {
        let b = std::fs::read(path).map_err(|e| e.to_string())?;
        serde_json::from_slice(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).map_err(|e| e.to_string())
    }

    /// Before the first `load`: a settings file that can't be read is copied, as the next save would write over it.
    /// Says what's wrong with it, and the copy's name (None: it couldn't be copied, so nothing may be saved).
    pub fn rescue(path: &Path) -> Option<(String, Option<String>)> {
        if !path.exists() {
            return None;
        }
        // another program may have it open for a moment
        for _ in 0..10 {
            if std::fs::read(path).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let why = Self::read(path).err()?;
        let day = crate::win::today();
        let copy = (1..1000)
            .map(|n| if n == 1 { format!("tray-settings.damaged-{day}.json") } else { format!("tray-settings.damaged-{day}-{n}.json") })
            .find(|n| !path.with_file_name(n).exists())
            .filter(|n| std::fs::copy(path, path.with_file_name(n)).is_ok());
        Some((why, copy))
    }

    pub fn load(path: &Path) -> Self {
        let existed = path.is_file();
        let mut s = Self::read(path).unwrap_or_default();
        if !existed {
            s.look_for = Some(vec![]); // nothing until the first-run page is told what
        } else if s.look_for.is_none() {
            s.setup_done = true; // set up before that page existed
        }
        s.packs_dir = beside(path, "extensions");
        // the modules: a setup from before they existed keeps everything it used; a fresh one starts with the core
        // and the gateway (only programs on this PC reach it, and apps need it)
        if s.extensions.is_none() {
            let on = existed;
            let mut m = BTreeMap::new();
            m.insert("llama".to_string(), on && !s.llama_models.is_empty());
            m.insert("gateway".to_string(), true);
            for k in ["services", "mcp", "sharing"] {
                m.insert(k.to_string(), on);
            }
            // new module: always starts off, even for a setup from before modules
            m.insert("hotspot".to_string(), false);
            s.extensions = Some(m);
        }
        // servers kept in this file before packs: each becomes a pack (once)
        if let Some(old) = s.legacy_services.take() {
            if !s.packs_dir.exists() {
                for mut v in old {
                    let d = default_services().into_iter().find(|d| d.id == v.id);
                    if let Some(d) = d {
                        if v.label.is_empty() {
                            v.label = d.label.clone();
                            v.description = d.description.clone();
                        }
                        if v.backend == "comfy" && v.exe.ends_with(r"standalone-env\python.exe") && d.exe.is_file() {
                            v.exe = d.exe; // an earlier build pointed ComfyUI at a Python without PyTorch
                        }
                    }
                    let _ = crate::packs::save(&s.packs_dir, &v);
                }
            }
        }
        s.services = crate::packs::load(&s.packs_dir).into_iter().filter_map(|p| p.service).collect();
        let migrated = s.pins.is_some();
        if let Some(pins) = s.pins.take() {
            s.items = pins.iter().filter_map(|k| kind(k)).map(|k| PanelItem::new(k.key, matches!(k.key, "vram" | "ram" | "context"))).collect();
            // new since that version
            if s.items.iter().filter(|i| !i.bar).count() < MAX_NUMBERS {
                s.items.push(PanelItem::new("last", false));
            }
        }
        s.items.retain(|i| kind(&i.key).is_some());
        s.fit_caps();
        if migrated {
            s.save(path);
        }
        s
    }

    pub fn bar_cap(&self) -> usize {
        MAX_SMALL_BARS + (self.bar_style == "main") as usize
    }

    /// Keep within the caps: extra bars become numbers, extra numbers are dropped.
    /// Readings whose module is off stay in the settings, hidden, and don't take a slot.
    pub fn fit_caps(&mut self) {
        let cap = self.bar_cap();
        let hotspot = self.ext("hotspot");
        let shows = |k: &str| k != "hotspot" || hotspot;
        let mut bars = 0;
        for i in self.items.iter_mut() {
            if !shows(&i.key) {
                continue;
            }
            if i.bar && !kind(&i.key).map(|k| k.can_bar).unwrap_or(false) {
                i.bar = false;
            }
            if i.bar {
                bars += 1;
                if bars > cap {
                    i.bar = false;
                }
            }
        }
        let mut numbers = 0;
        self.items.retain(|i| {
            if !shows(&i.key) {
                return true;
            }
            if i.bar {
                return true;
            }
            numbers += 1;
            numbers <= MAX_NUMBERS
        });
        // two readings in the mini widget besides status; readings whose module is off don't count
        let mut stats = 0;
        self.mini_stats.retain(|k| {
            if !shows(k) {
                return true;
            }
            stats += 1;
            stats <= 2
        });
    }
    pub fn save(&self, path: &Path) {
        if self.hold {
            return;
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, s);
        }
    }
}

// ---- start with Windows: HKCU\...\Run, which Task Manager's Startup apps lists and toggles ------

#[cfg(windows)]
fn open_key(path: &str, write: bool) -> Option<HKEY> {
    let mut key: HKEY = std::ptr::null_mut();
    let access = if write { KEY_READ | KEY_WRITE } else { KEY_READ };
    let rc = unsafe {
        if write {
            RegCreateKeyExW(HKEY_CURRENT_USER, wide(path).as_ptr(), 0, std::ptr::null(), 0, access,
                            std::ptr::null(), &mut key, std::ptr::null_mut())
        } else {
            RegOpenKeyExW(HKEY_CURRENT_USER, wide(path).as_ptr(), 0, access, &mut key)
        }
    };
    (rc == ERROR_SUCCESS).then_some(key)
}

#[cfg(windows)]
fn read_value(path: &str, name: &str) -> Option<Vec<u8>> {
    let key = open_key(path, false)?;
    let mut len: u32 = 0;
    let name = wide(name);
    unsafe {
        let mut out = None;
        if RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), &mut len) == ERROR_SUCCESS {
            let mut buf = vec![0u8; len as usize];
            if RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), std::ptr::null_mut(), buf.as_mut_ptr(), &mut len) == ERROR_SUCCESS {
                buf.truncate(len as usize);
                out = Some(buf);
            }
        }
        RegCloseKey(key);
        out
    }
}

#[cfg(windows)]
fn delete_value(path: &str, name: &str) {
    if let Some(key) = open_key(path, true) {
        unsafe {
            windows_sys::Win32::System::Registry::RegDeleteValueW(key, wide(name).as_ptr());
            RegCloseKey(key);
        }
    }
}

#[cfg(windows)]
fn write_value(path: &str, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) {
    if let Some(key) = open_key(path, true) {
        unsafe {
            RegSetValueExW(key, wide(name).as_ptr(), 0, kind, data.as_ptr(), data.len() as u32);
            RegCloseKey(key);
        }
    }
}

#[cfg(windows)]
/// On when the Run entry exists and Task Manager hasn't marked it disabled (odd first byte in StartupApproved).
pub fn autostart_enabled() -> bool {
    if read_value(RUN_KEY, RUN_VALUE).is_none() {
        return false;
    }
    match read_value(APPROVED_KEY, RUN_VALUE) {
        Some(v) if !v.is_empty() => v[0] & 1 == 0,
        _ => true,
    }
}

#[cfg(windows)]
/// Same effect as Task Manager's Enable/Disable: the entry stays listed there either way.
pub fn set_autostart(exe: &Path, on: bool) {
    let cmd = format!("\"{}\" --autostart", exe.display());
    let data: Vec<u8> = wide(&cmd).iter().flat_map(|c| c.to_le_bytes()).collect();
    write_value(RUN_KEY, RUN_VALUE, REG_SZ, &data);
    let mut approved = [0u8; 12];
    approved[0] = if on { 2 } else { 3 };
    if !on {
        let ft = crate::win::now_filetime();
        approved[4..12].copy_from_slice(&ft.to_le_bytes());
    }
    write_value(APPROVED_KEY, RUN_VALUE, REG_BINARY, &approved);
}

#[cfg(windows)]
/// Keep the Run entry pointing at this exe if it was moved (without changing on/off).
pub fn refresh_autostart_path(exe: &Path) {
    // the entry from before the app was renamed: same choice, new name
    if read_value(RUN_KEY, OLD_RUN_VALUE).is_some() {
        let on = !matches!(read_value(APPROVED_KEY, OLD_RUN_VALUE), Some(v) if v.first().is_some_and(|b| b & 1 == 1));
        if read_value(RUN_KEY, RUN_VALUE).is_none() {
            set_autostart(exe, on);
        }
        delete_value(RUN_KEY, OLD_RUN_VALUE);
        delete_value(APPROVED_KEY, OLD_RUN_VALUE);
    }
    if let Some(v) = read_value(RUN_KEY, RUN_VALUE) {
        let current = String::from_utf16_lossy(&v.chunks(2).map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)])).collect::<Vec<_>>());
        // only when the program it starts is gone (this one was moved): another copy that's still there keeps its entry
        let named = current.trim_start_matches('"').split('"').next().unwrap_or("").trim().to_string();
        if !current.contains(&exe.display().to_string()) && !Path::new(&named).is_file() {
            let on = autostart_enabled();
            set_autostart(exe, on);
        }
    }
}

// ---- start at sign-in on Linux: a file in ~/.config/autostart, which every desktop reads ------------

#[cfg(unix)]
fn autostart_file() -> PathBuf {
    crate::linux::dirs::config_home().join("autostart").join("qwktray.desktop")
}

/// On when the file is there and no desktop's own settings have turned it off in it.
#[cfg(unix)]
pub fn autostart_enabled() -> bool {
    std::fs::read_to_string(autostart_file()).is_ok_and(|t| !t.lines().any(|l| matches!(l.trim(), "Hidden=true" | "X-GNOME-Autostart-enabled=false")))
}

#[cfg(unix)]
pub fn set_autostart(exe: &Path, on: bool) {
    let file = autostart_file();
    if !on {
        let _ = std::fs::remove_file(file);
        return;
    }
    let text = format!(
        "[Desktop Entry]\nType=Application\nName=QwkTray\nComment=Runs your local AI models\nExec={} --autostart\nIcon=qwktray\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        exec_quoted(&launcher(exe))
    );
    let _ = file.parent().map(std::fs::create_dir_all);
    if let Err(e) = std::fs::write(&file, text) {
        crate::log(&format!("couldn't write {}: {e}", file.display()));
    }
}

/// What starts this copy the next time: an AppImage's own file, as what's inside it is only there while it runs.
#[cfg(unix)]
pub fn launcher(exe: &Path) -> PathBuf {
    std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| p.is_file()).unwrap_or_else(|| exe.to_path_buf())
}

/// A path as a desktop file's Exec line has it: in quotes, with what's special there marked.
#[cfg(unix)]
fn exec_quoted(p: &Path) -> String {
    let mut out = String::from("\"");
    for c in p.display().to_string().chars() {
        match c {
            '"' | '`' | '$' => out += &format!("\\\\{c}"),
            '\\' => out += "\\\\\\\\",
            '%' => out += "%%",
            c => out.push(c),
        }
    }
    out + "\""
}

/// Keep the file pointing at this program if it was moved (without changing on/off).
#[cfg(unix)]
pub fn refresh_autostart_path(exe: &Path) {
    let Ok(text) = std::fs::read_to_string(autostart_file()) else { return };
    let named = text.lines().find_map(|l| l.strip_prefix("Exec=\"")?.split('"').next()).unwrap_or("").to_string();
    // only when the program it starts is gone: another copy that's still there keeps its entry
    if autostart_enabled() && !Path::new(&named).is_file() {
        set_autostart(exe, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_default_model_does_when_idle() {
        let mut s = Settings::default();
        s.services = default_services();
        let voice = s.services[0].id.clone();
        s.policy.insert(voice.clone(), "keep".into());
        s.policy.insert("a".into(), "keep".into());
        s.set_default("llama:b");
        assert!(!s.is_default("a") && s.is_default("llama:b") && s.policy[&voice] == "keep", "one default model; a voice kept loaded stays");
        assert!(s.stays("llama:b"), "as it was before there was a choice");
        assert_eq!((s.idle_min_of("llama:b"), s.idle_min_of("a")), (Some(0), s.idle_unload_min));
        // llama.cpp has no server without a model
        for (set, strata, llama) in [("standby", Rest::Standby, Rest::Offline), ("offline", Rest::Offline, Rest::Offline), ("", Rest::Ready, Rest::Ready)] {
            s.default_rest = set.into();
            assert_eq!((s.rest("a"), s.rest("llama:b")), (strata, llama));
        }
        s.default_rest = "offline".into();
        s.idle_unload_min = Some(30);
        assert_eq!(s.idle_min_of("llama:b"), Some(30));
        s.idle_unload_min = Some(0);
        assert_eq!((s.idle_min_of("llama:b"), s.idle_min_of("a")), (Some(s.default_back_min), Some(0)), "\"never\" is for the others");
        s.set_default("");
        assert!(!s.is_default("llama:b") && s.policy[&voice] == "keep");
    }

    #[test]
    fn each_state_has_its_own_word() {
        let mut s = Settings::default();
        assert_eq!(["ready", "unloaded", "loading", "working", "down"].map(|k| s.status_word(k)), ["Online", "Standby", "Loading", "Working", "Offline"]);
        // the set picked before the states had their own choices still counts
        s.status_names = "loaded".into();
        assert_eq!((s.status_word("ready"), s.status_word("down")), ("Loaded".into(), "Stopped".into()));
        s.status_words.insert("down".into(), "Idle".into());
        assert_eq!((s.status_word("down"), s.status_word("unloaded")), ("Idle".into(), "Unloaded".into()));
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.status_word("down"), "Idle");
    }
}
