//! The Installs page's part without a window: a short list of models that suit this PC, any GGUF from a Hugging Face link, llama.cpp itself, and
//! Strata's own setup for bigger ones. Nothing here goes online until the user clicks. Every file from Hugging Face and
//! llama.cpp's releases is checked against its published SHA-256 (net.rs); Strata's installer checks its own.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::net::{self, Ctl, Remote, STOPPED};

const NO_WINDOW: u32 = 0x0800_0000; // CREATE_NO_WINDOW
const GIB: f64 = (1u64 << 30) as f64;

/// A model to download and run with llama.cpp. Saved while it's unfinished, so it can go on after a restart.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Plan {
    /// its folder's name, and what tells it apart
    pub key: String,
    pub label: String,
    pub what: String,
    /// "owner/model" on Hugging Face
    pub repo: String,
    pub license: String,
    /// the model's file, or its parts in order
    pub files: Vec<Remote>,
    /// the file it reads pictures with
    pub mmproj: Option<Remote>,
    /// a mixture of experts: runs well with part of it in RAM
    pub moe: bool,
}

impl Plan {
    pub fn all(&self) -> impl Iterator<Item = &Remote> {
        self.files.iter().chain(self.mmproj.iter())
    }

    pub fn bytes(&self) -> u64 {
        self.all().map(|f| f.size).sum()
    }

    pub fn dir(&self, models: &Path) -> PathBuf {
        models.join(&self.key)
    }

    /// How much is here already, finished or not.
    pub fn have(&self, models: &Path) -> u64 {
        self.all().map(|f| net::have(f, &self.dir(models).join(&f.name))).sum()
    }
}

// ---- the list ------------------------------------------------------------------------------------

struct Pick {
    label: &'static str,
    what: &'static str,
    repo: &'static str,
    /// the exact version the sizes and checksums below belong to
    rev: &'static str,
    file: (&'static str, u64, &'static str),
    mmproj: (&'static str, u64, &'static str),
    moe: bool,
}

/// Smallest first. All Apache-2.0 on Hugging Face (checked 2026-12-23).
const PICKS: [Pick; 5] = [
    Pick {
        label: "Gemma 4 E2B", what: "Small and quick, for almost any PC", repo: "unsloth/gemma-4-E2B-it-GGUF", rev: "0314792d7f1f7e229411f620751375812bb9faf2",
        file: ("gemma-4-E2B-it-Q4_K_M.gguf", 3106738272, "740185b21d22ceb83a11c3aa62ad5842ef32c70f6096d756bbee85a1e4ec34b8"),
        mmproj: ("mmproj-BF16.gguf", 986833728, "a402f10fb5780bf91d03a10cd89061139f522bee2e679b1291bbfdcd71d9547d"),
        moe: false,
    },
    Pick {
        label: "Qwen3.5 4B", what: "Light, for cards with 6 to 8 GB", repo: "unsloth/Qwen3.5-4B-GGUF", rev: "e87f176479d0855a907a41277aca2f8ee7a09523",
        file: ("Qwen3.5-4B-Q4_K_M.gguf", 2740937888, "00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4"),
        mmproj: ("mmproj-BF16.gguf", 675569344, "302b92d565080b9cc0281186979ae75a7429ec23d14f6f7607a035539b21f3a6"),
        moe: false,
    },
    Pick {
        label: "Qwen3.5 9B", what: "A good all-rounder, for cards with 8 GB or more", repo: "unsloth/Qwen3.5-9B-GGUF", rev: "3885219b6810b007914f3a7950a8d1b469d598a5",
        file: ("Qwen3.5-9B-Q4_K_M.gguf", 5680522464, "03b74727a860a56338e042c4420bb3f04b2fec5734175f4cb9fa853daf52b7e8"),
        mmproj: ("mmproj-BF16.gguf", 921705024, "853698ce7aa6c7ba732478bad280240969ddf7b0fcbf93900046f63903a83383"),
        moe: false,
    },
    Pick {
        label: "Gemma 4 12B", what: "More capable, for cards with 12 GB or more", repo: "unsloth/gemma-4-12b-it-GGUF", rev: "fc034cfff751157913579611efad8462ac1be606",
        file: ("gemma-4-12b-it-Q4_K_M.gguf", 7121861440, "0a270ec9fe6b34f4a0d33992b6135117b484ebc4766ab76b51d4ae8c457e4c42"),
        mmproj: ("mmproj-BF16.gguf", 175115840, "2e269f906eb15169ee9ce880ea649bd6d42d4964c21f8ede10d0d0efc738bcbb"),
        moe: false,
    },
    Pick {
        label: "Gemma 4 26B", what: "Bigger: shares its work between the card and RAM", repo: "unsloth/gemma-4-26B-A4B-it-GGUF", rev: "c099eb48e663fd284577b04978a94ffccb261841",
        file: ("gemma-4-26B-A4B-it-UD-Q4_K_M.gguf", 16947541728, "f2c28b3dc4776931ac6f879e11f203dec637ea0f14267a86ec8f6165f63f293f"),
        mmproj: ("mmproj-BF16.gguf", 1194828256, "41926ed5f1403cf5add23b0684992805ea6f97253096132e769e65646b8cef9d"),
        moe: true,
    },
];

pub fn picks() -> Vec<Plan> {
    PICKS
        .iter()
        .map(|p| {
            let remote = |(name, size, sha): (&str, u64, &str)| Remote { url: file_url(p.repo, p.rev, name), name: name.into(), size, sha256: sha.into() };
            Plan {
                key: key_of(p.file.0),
                label: p.label.into(),
                what: p.what.into(),
                repo: p.repo.into(),
                license: "Apache-2.0".into(),
                files: vec![remote(p.file)],
                mmproj: Some(remote(p.mmproj)),
                moe: p.moe,
            }
        })
        .collect()
}

/// A name that's safe as a file or folder.
fn safe(s: &str) -> String {
    let t: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
    t.trim_matches(['-', '.']).to_string()
}

fn key_of(file: &str) -> String {
    let stem = file.strip_suffix(".gguf").unwrap_or(file);
    safe(stem.rfind("-00001-of-").map(|i| &stem[..i]).unwrap_or(stem))
}

fn file_url(repo: &str, rev: &str, path: &str) -> String {
    let enc: String = path.bytes().map(|b| if b.is_ascii_alphanumeric() || b"._-/".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    format!("https://huggingface.co/{repo}/resolve/{rev}/{enc}")
}

pub fn size_text(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb >= 100.0 { format!("{gb:.0} GB") } else if gb >= 1.0 { format!("{gb:.1} GB") } else { format!("{:.0} MB", bytes as f64 / 1e6) }
}

// ---- does it fit ---------------------------------------------------------------------------------

/// How well something suits this PC: 0 good, 1 slow, 2 too big. And the words for it.
pub type Fit = (i32, &'static str);

/// llama.cpp's buffers and a 16K context, beside the model (GiB; see LLAMA_BUFFERS_GB in main.rs).
const BESIDE: f64 = 1.7;
const PICTURES: f64 = 1.2;
/// what Windows and other apps keep of the card
const OTHERS: f64 = 0.8;

/// `vram`, `ram`: this PC's, in GiB. Says too whether the pictures file has to stay out for it to fit.
pub fn fit(p: &Plan, vram: f64, ram: f64) -> (Fit, bool) {
    let w = p.files.iter().map(|f| f.size).sum::<u64>() as f64 / GIB;
    let eyes = p.mmproj.as_ref().map(|m| m.size as f64 / GIB + PICTURES).unwrap_or(0.0);
    let room = vram - OTHERS;
    if w + eyes + BESIDE <= room {
        return ((0, "Fits your graphics card"), false);
    }
    if w + BESIDE <= room {
        return ((0, "Fits your graphics card, without reading pictures"), true);
    }
    if p.moe {
        // the experts, most of the file, can be in RAM
        let on_card = w * 0.2 + eyes + BESIDE;
        let in_ram = w * 0.8 - (room - on_card).max(0.0);
        if on_card <= room && in_ram + 6.0 <= ram {
            return ((0, "Fits, with part of it in RAM"), false);
        }
    }
    if w + 5.0 > ram {
        return ((2, "Too big for this PC's memory"), true);
    }
    if room < 1.5 {
        return ((1, "Runs on the processor: slower"), true);
    }
    ((1, "Bigger than your graphics card: slow"), true)
}

/// The one to suggest: the biggest that fits the card whole.
pub fn best(plans: &[Plan], vram: f64, ram: f64) -> Option<String> {
    plans.iter().filter(|p| !p.moe && fit(p, vram, ram).0.0 == 0).next_back().or_else(|| plans.first().filter(|p| fit(p, vram, ram).0.0 < 2)).map(|p| p.key.clone())
}

/// How many of a dense model's layers to put on a card it doesn't fit on whole.
pub fn layers_on_card(p: &Plan, layers: u32, vram: f64) -> i32 {
    let w = p.files.iter().map(|f| f.size).sum::<u64>() as f64 / GIB;
    let share = ((vram - OTHERS - BESIDE) / w.max(0.1)).clamp(0.0, 1.0);
    if share >= 1.0 { 999 } else { (layers as f64 * share).floor() as i32 }
}

// ---- a Hugging Face link -------------------------------------------------------------------------

/// "owner/model" or any link to it: (repo, version, the file it points at).
pub fn parse_link(text: &str) -> Option<(String, String, Option<String>)> {
    let t = text.trim();
    let t = t.strip_prefix("https://").or_else(|| t.strip_prefix("http://")).unwrap_or(t);
    let t = ["huggingface.co/", "www.huggingface.co/", "hf.co/"].iter().find_map(|h| t.strip_prefix(h)).unwrap_or(t);
    let t = t.split(['?', '#']).next()?;
    let parts: Vec<&str> = t.split('/').filter(|p| !p.is_empty()).collect();
    let name = |s: &str| !s.is_empty() && !s.starts_with('.') && s.len() <= 96 && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    let (owner, model) = (*parts.first()?, *parts.get(1)?);
    if !name(owner) || !name(model) || owner.contains('.') || matches!(owner, "datasets" | "spaces" | "api") {
        return None;
    }
    let (mut rev, mut file) = ("main".to_string(), None);
    if parts.len() > 3 && matches!(parts[2], "blob" | "resolve" | "tree") {
        if !name(parts[3]) {
            return None;
        }
        rev = parts[3].to_string();
        file = parts.last().filter(|f| parts.len() > 4 && f.ends_with(".gguf")).map(|f| f.replace("%20", " "));
    }
    Some((format!("{owner}/{model}"), rev, file))
}

/// The models a link offers, smallest first.
pub fn look(text: &str) -> Result<Vec<Plan>, String> {
    let (repo, rev, file) = parse_link(text).ok_or("Paste a Hugging Face link, or a name like owner/model")?;
    let a = net::get(&format!("https://huggingface.co/api/models/{repo}/revision/{rev}?blobs=true"), 0).map_err(|e| format!("Couldn't look it up: {e}"))?;
    match a.status {
        200 => {}
        401 | 403 | 404 => return Err(format!("{repo} isn't there, or it's private")),
        s => return Err(format!("Hugging Face answered {s}. Try again later")),
    }
    let v: Value = serde_json::from_str(&a.text()?).map_err(|_| "Hugging Face's answer made no sense")?;
    variants(&repo, &v, file.as_deref())
}

/// The GGUF models in a Hugging Face listing.
fn variants(repo: &str, v: &Value, only: Option<&str>) -> Result<Vec<Plan>, String> {
    if !matches!(&v["gated"], Value::Null | Value::Bool(false)) {
        return Err(format!("{repo} asks you to accept its terms on Hugging Face first, which the app can't do. Look for another copy of it"));
    }
    let kind = v["pipeline_tag"].as_str().unwrap_or("");
    if ["to-image", "to-video", "to-speech", "to-audio", "speech-recognition", "feature-extraction", "similarity", "ranking"].iter().any(|k| kind.ends_with(k)) {
        return Err(format!("{repo} isn't a chat model ({kind})"));
    }
    let rev = v["sha"].as_str().filter(|s| s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())).ok_or("Hugging Face's answer made no sense")?;
    let license = v["cardData"]["license_name"].as_str().or(v["cardData"]["license"].as_str()).unwrap_or("not stated").to_string();
    let files: Vec<(&str, Remote)> = v["siblings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let path = s["rfilename"].as_str().filter(|p| p.ends_with(".gguf"))?;
            let sha = s["lfs"]["sha256"].as_str().filter(|h| h.len() == 64)?;
            let name = safe(path.rsplit('/').next()?);
            Some((path, Remote { url: file_url(repo, rev, path), name, size: s["lfs"]["size"].as_u64()?, sha256: sha.into() }))
        })
        .collect();
    let rider = |path: &str| {
        let n = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
        ["mmproj", "mtp", "dflash", "imatrix"].iter().any(|k| n.starts_with(k)) || n.contains("-draft") || n.contains("imatrix") || path.to_ascii_lowercase().starts_with("mtp/")
    };
    let eyes = ["mmproj-BF16.gguf", "mmproj-F16.gguf"]
        .iter()
        .find_map(|n| files.iter().find(|(p, _)| p == n))
        .or_else(|| files.iter().find(|(p, _)| p.rsplit('/').next().unwrap_or(p).to_ascii_lowercase().starts_with("mmproj")))
        .map(|f| f.1.clone());
    let mut out: Vec<Plan> = vec![];
    for (path, f) in files.iter().filter(|(p, _)| !rider(p)) {
        let stem = f.name.trim_end_matches(".gguf");
        let mut all = vec![f.clone()];
        if let Some(i) = stem.rfind("-of-").filter(|i| *i > 6 && stem.as_bytes()[i - 6] == b'-') {
            // a split model: listed once, by its first part, with the rest in order
            let (n, total) = (&stem[i - 5..i], &stem[i + 4..]);
            if n != "00001" {
                continue;
            }
            let count: usize = total.parse().unwrap_or(0);
            let base = &path[..path.rfind("-00001-of-").unwrap_or(0)];
            all = (1..=count).filter_map(|k| files.iter().find(|(p, _)| *p == format!("{base}-{k:05}-of-{total}.gguf")).map(|f| f.1.clone())).collect();
            if count == 0 || all.len() != count {
                continue; // a part is missing
            }
        }
        let key = key_of(&f.name);
        if key.is_empty() || only.is_some_and(|o| key_of(&safe(o)) != key && !all.iter().any(|x| x.name == safe(o))) || out.iter().any(|p| p.key == key) {
            continue;
        }
        out.push(Plan { label: key.clone(), key, what: String::new(), repo: repo.into(), license: license.clone(), files: all, mmproj: eyes.clone(), moe: looks_moe(repo) });
    }
    if out.is_empty() {
        return Err(format!("{repo} has no GGUF model. Look for one with GGUF in its name"));
    }
    out.sort_by_key(Plan::bytes);
    out.truncate(40);
    Ok(out)
}

/// "…-35B-A3B…": the makers' way to say a model is a mixture of experts. (The file itself says for sure, once it's here.)
fn looks_moe(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    n.contains("MOE") || n.contains("GPT-OSS") || n.split(['-', '_']).any(|p| p.strip_prefix('A').and_then(|r| r.strip_suffix('B')).is_some_and(|d| d.parse::<f32>().is_ok()))
}

// ---- llama.cpp -----------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Flavour {
    /// NVIDIA, RTX and GTX 16 cards with a recent driver: the fastest there
    Cuda,
    /// every other card; without one it uses the processor
    Vulkan,
}

/// The llama.cpp release that's been tried with this app. New ones come out several times a day.
pub const BUILD: &str = "b13435";

impl Flavour {
    pub fn for_card(name: &str, driver: &str) -> Flavour {
        let n = name.to_ascii_uppercase();
        // llama.cpp's CUDA build for Linux comes without NVIDIA's libraries: it's only of use where CUDA is installed
        #[cfg(unix)]
        if !crate::linux::dl::there("libcublas.so.13") {
            return Flavour::Vulkan;
        }
        let new_enough = n.contains("RTX") || n.contains("GTX 16");
        if n.contains("NVIDIA") && new_enough && nvidia_version(driver).is_some_and(|v| v >= 580.0) { Flavour::Cuda } else { Flavour::Vulkan }
    }

    fn files(self) -> Vec<Remote> {
        let f = |name: &str, size: u64, sha: &str| Remote { url: format!("https://github.com/ggml-org/llama.cpp/releases/download/{BUILD}/{name}"), name: name.into(), size, sha256: sha.into() };
        #[cfg(unix)]
        return match self {
            Flavour::Cuda => vec![f("llama-b13435-bin-ubuntu-cuda-13.5-x64.tar.gz", 228009079, "8755bb668d6e8f8fe3141f01e180444a687abb9b1d3802d75af5d007a723febc")],
            Flavour::Vulkan => vec![f("llama-b13435-bin-ubuntu-vulkan-x64.tar.gz", 29285949, "ee501b9984abf969c13f98bf05b71046f8d15020fcf7049af11bc17769afc2e4")],
        };
        #[cfg(windows)]
        match self {
            Flavour::Cuda => vec![
                f("llama-b13435-bin-win-cuda-13.5-x64.zip", 230106910, "87fbc108d57e6aad439463efa6d1753702eae45fecbca133616247e5b6737dde"),
                f("cudart-llama-bin-win-cuda-13.5-x64.zip", 426314199, "c2bf4cc202bfbaaa7a0b75f5082457c3811326947bb216059b72839d844e9cba"),
            ],
            Flavour::Vulkan => vec![f("llama-b13435-bin-win-vulkan-x64.zip", 30929806, "3944d9c22ea564b768eff65086dd701686912b9d4c4f88306dff6fe9c35fffc4")],
        }
    }

    pub fn bytes(self) -> u64 {
        self.files().iter().map(|f| f.size).sum()
    }

    fn tag(self) -> &'static str {
        match self { Flavour::Cuda => "cuda", Flavour::Vulkan => "vulkan" }
    }
}

/// Windows writes NVIDIA's 621.47 as 32.0.16.2147.
fn nvidia_version(driver: &str) -> Option<f64> {
    // "580.95.05" on Linux
    #[cfg(unix)]
    return driver.split('.').take(2).collect::<Vec<_>>().join(".").parse().ok();
    #[cfg(windows)]
    nvidia_version_on_windows(driver)
}

#[cfg_attr(unix, allow(dead_code))]
fn nvidia_version_on_windows(driver: &str) -> Option<f64> {
    let digits: String = driver.chars().filter(char::is_ascii_digit).collect();
    let last = digits.get(digits.len().checked_sub(5)?..)?;
    last.parse::<f64>().ok().map(|v| v / 100.0)
}

/// Where the app puts llama.cpp.
pub fn engines_dir() -> PathBuf {
    #[cfg(unix)]
    return crate::linux::dirs::data().join("llama.cpp");
    #[cfg(windows)]
    crate::win::local_data().unwrap_or_default().join(r"QwkTray\llama.cpp")
}

/// llama.cpp needs Microsoft's Visual C++ runtime. Most PCs have it from some other program.
pub fn has_runtime() -> bool {
    if cfg!(unix) {
        return true; // it comes with what it needs
    }
    let sys = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("System32");
    ["msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll"].iter().all(|f| sys.join(f).is_file())
}
pub const RUNTIME_URL: &str = "https://aka.ms/vs/17/release/vc_redist.x64.exe";

/// Download and unpack llama.cpp, and see that it runs. Returns its folder.
pub fn install_engine(root: &Path, flavour: Flavour, base: u64, ctl: &Ctl) -> Result<PathBuf, String> {
    install(root, &format!("{BUILD}-{}", flavour.tag()), &flavour.files(), base, ctl, |dir| works(dir, flavour))
}

fn install(root: &Path, name: &str, files: &[Remote], base: u64, ctl: &Ctl, check: impl Fn(&Path) -> Result<(), String>) -> Result<PathBuf, String> {
    let dest = root.join(name);
    if crate::llama::server_exe(&dest).is_file() {
        ctl.done.store(base + files.iter().map(|f| f.size).sum::<u64>(), Ordering::Relaxed);
        return Ok(dest); // it got its name after it was tried
    }
    let zips = root.join("downloads");
    let mut at = base;
    for f in files {
        net::fetch(f, &zips.join(&f.name), at, ctl)?;
        at += f.size;
    }
    ctl.say("Unpacking llama.cpp");
    // unpacked under another name first, so a half-unpacked one is never used
    let fresh = root.join(format!("{name}.new"));
    let _ = std::fs::remove_dir_all(&fresh);
    std::fs::create_dir_all(&fresh).map_err(|e| format!("couldn't make {}: {e}", fresh.display()))?;
    for f in files {
        unzip(&zips, &f.name, &fresh)?;
    }
    let result = if crate::llama::server_exe(&fresh).is_file() {
        ctl.say("Trying llama.cpp");
        check(&fresh)
    } else {
        Err("llama-server wasn't in the download".into())
    };
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&fresh);
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&fresh, &dest).map_err(|e| format!("couldn't name {}: {e}", dest.display()))?;
    for f in files {
        let _ = std::fs::remove_file(zips.join(&f.name));
    }
    let _ = std::fs::remove_dir(&zips);
    ctl.say("");
    Ok(dest)
}

/// Unpack with Windows' own tar. Both paths are given relative to the zip's folder: tar garbles letters outside
/// the system's code page, and a user name can have those.
fn unzip(zips: &Path, zip: &str, to: &Path) -> Result<(), String> {
    use crate::win::CommandExt;
    // (.tar.gz on Linux, with a folder around it all)
    #[cfg(unix)]
    let (tar, strip) = (PathBuf::from("tar"), &["--strip-components=1"][..]);
    #[cfg(windows)]
    let strip: &[&str] = &[];
    #[cfg(windows)]
    let tar = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join(r"System32\tar.exe");
    let to = format!("../{}", to.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
    let out = Command::new(tar)
        .args(["-xf", zip, "-C", &to])
        .args(strip)
        .current_dir(zips)
        .stdin(Stdio::null())
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("couldn't unpack {zip}: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("couldn't unpack {zip}: {}", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("tar failed"))) }
}

/// What the check says when CUDA can't use the card: the Vulkan build is tried then.
pub const NO_CUDA: &str = "CUDA doesn't see the graphics card";

/// Does this llama.cpp run here, and see the card?
pub fn works(dir: &Path, flavour: Flavour) -> Result<(), String> {
    use crate::win::CommandExt;
    let out = Command::new(crate::llama::server_exe(dir))
        .arg("--list-devices")
        .current_dir(dir)
        .stdin(Stdio::null())
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("couldn't run llama.cpp: {e}"))?;
    if out.status.code() == Some(0xC000_0135u32 as i32) {
        return Err("llama.cpp needs Microsoft's Visual C++ runtime".into());
    }
    if !out.status.success() {
        return Err(format!("llama.cpp doesn't run on this PC ({})", out.status));
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    if flavour == Flavour::Cuda && !text.contains("CUDA0") { Err(NO_CUDA.into()) } else { Ok(()) }
}

/// Everything for one model: llama.cpp first when `engine` says so, then its files. Returns llama.cpp's folder when it
/// was installed here.
pub fn get_model(p: &Plan, models: &Path, engine: Option<Flavour>, ctl: &Ctl) -> Result<Option<PathBuf>, String> {
    let extra = engine.map(Flavour::bytes).unwrap_or(0);
    let left = p.bytes().saturating_sub(p.have(models));
    let need = left + (1 << 30); // some room to spare
    if let Some(free) = net::disk_free(models).filter(|f| *f < need) {
        return Err(format!("Not enough space: it needs {}, and {} is free on that disk", size_text(need), size_text(free)));
    }
    let mut dir = None;
    if let Some(f) = engine {
        let root = engines_dir();
        // zipped and unpacked, side by side for a moment
        if let Some(free) = net::disk_free(&root).filter(|x| *x < extra * 4) {
            return Err(format!("Not enough space for llama.cpp: it needs {}, and {} is free", size_text(extra * 4), size_text(free)));
        }
        dir = Some(match install_engine(&root, f, 0, ctl) {
            Err(e) if e == NO_CUDA => {
                crate::log("llama.cpp: CUDA doesn't see the card, using Vulkan");
                install_engine(&root, Flavour::Vulkan, 0, ctl)?
            }
            r => r?,
        });
    }
    let mut at = extra;
    for f in p.all() {
        net::fetch(f, &p.dir(models).join(&f.name), at, ctl)?;
        at += f.size;
    }
    Ok(dir)
}

/// Delete what an unfinished download left: only its own .part files, and the folder if that empties it.
pub fn forget(p: &Plan, models: &Path) {
    let dir = p.dir(models);
    for f in p.all() {
        let _ = std::fs::remove_file(net::part(&dir.join(&f.name)));
    }
    let _ = std::fs::remove_dir(&dir);
}

// ---- Strata --------------------------------------------------------------------------------------

/// A bigger model Strata sets up itself.
pub struct Big {
    /// the preset it's saved as
    pub key: &'static str,
    pub label: &'static str,
    pub what: &'static str,
    /// where Strata gets it, on Hugging Face (Apache-2.0, checked 2026-12-23)
    pub repo: &'static str,
    family: &'static str,
    model: &'static str,
    /// the download, in GB
    pub gb: f64,
    /// VRAM and RAM it needs together, in GB (both from Strata's own catalog, 2026-12-23)
    memory: f64,
}

pub const BIG: [Big; 3] = [
    Big { key: "inkling-2-mini", label: "Inkling 2 Mini", what: "The smallest of these", repo: "strata-engine/Inkling-2-Mini-Strata", family: "inkling-2-mini", model: "SQ-15", gb: 15.5, memory: 14.4 },
    Big { key: "qwen4-35b-compact", label: "Qwen4 35B Compact", what: "For cards with 12 to 16 GB", repo: "strata-engine/Qwen4-35B-A3B-Strata", family: "qwen4-35b-a3b", model: "Compact", gb: 28.1, memory: 31.3 },
    Big { key: "qwen4-35b-balanced", label: "Qwen4 35B Balanced", what: "For cards with 24 GB", repo: "strata-engine/Qwen4-35B-A3B-Strata", family: "qwen4-35b-a3b", model: "Balanced", gb: 37.7, memory: 40.9 },
];

const STRATA_FEED: &str = "https://github.com/Niko1221/Strata/releases/latest/download";

impl Big {
    pub fn fit(&self, vram: f64, ram: f64) -> Fit {
        let all = vram + ram;
        if vram < 5.5 {
            (2, "Needs an NVIDIA or AMD card with 6 GB or more")
        } else if self.memory + 6.0 <= all {
            (0, "Fits, shared between the card and RAM")
        } else if self.memory <= all + 8.0 {
            (1, "Tight on memory: slower")
        } else {
            (2, "Too big for this PC's memory")
        }
    }

    pub fn bytes(&self) -> u64 {
        (self.gb * 1e9) as u64
    }
}

/// "…: 1.2 of 28.1 GB" in a line of Strata's: (done, total) in GB.
fn of_gb(line: &str) -> Option<(f64, f64)> {
    let (before, after) = line.split_once(" of ")?;
    let total = after.split(" GB").next().filter(|t| t.len() < after.len())?.trim().parse().ok()?;
    let done = before.rsplit([' ', ':', '(']).next()?.parse().ok()?;
    Some((done, total))
}

#[cfg(unix)]
use crate::linux::proc::Group as Job;

#[cfg(windows)]
/// A Windows job: everything a program starts, to stop together and to count what it writes.
struct Job(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Job {
    fn of(child: &std::process::Child) -> Option<Job> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
        unsafe {
            let j = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if j.is_null() {
                return None;
            }
            let job = Job(j);
            (AssignProcessToJobObject(j, child.as_raw_handle() as _) != 0).then_some(job)
        }
    }

    fn end(&self) {
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1) };
    }

    fn written(&self) -> u64 {
        use windows_sys::Win32::System::JobObjects::{JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION, JobObjectBasicAndIoAccountingInformation, QueryInformationJobObject};
        unsafe {
            let mut i: JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let ok = QueryInformationJobObject(self.0, JobObjectBasicAndIoAccountingInformation, &mut i as *mut _ as *mut _, std::mem::size_of_val(&i) as u32, std::ptr::null_mut());
            if ok == 0 { 0 } else { i.IoInfo.WriteTransferCount }
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        // letting go doesn't end anything: the model server Strata started goes on
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// Run a program with no window, its output in `log`, until it ends; `line` gets its newest line now and then.
fn watch(mut cmd: Command, log: &Path, ctl: &Ctl, mut line: impl FnMut(&str, u64)) -> Result<(), String> {
    use crate::win::CommandExt;
    let file = std::fs::File::create(log).map_err(|e| format!("couldn't write {}: {e}", log.display()))?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(file.try_clone().map_err(|e| e.to_string())?)
        .stderr(file)
        .creation_flags(NO_WINDOW)
        .spawn()
        .map_err(|e| format!("couldn't start it: {e}"))?;
    let job = Job::of(&child);
    let last = || {
        let t = String::from_utf8_lossy(&std::fs::read(log).unwrap_or_default()).into_owned();
        t.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string()
    };
    loop {
        if ctl.stopped() {
            match &job {
                Some(j) => j.end(),
                None => drop(child.kill()),
            }
            let _ = child.wait();
            return Err(STOPPED.into());
        }
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(()),
            Ok(Some(_)) => {
                let t = String::from_utf8_lossy(&std::fs::read(log).unwrap_or_default()).into_owned();
                let why = t.lines().rev().map(str::trim).find(|l| l.starts_with("[X]")).map(|l| l[3..].trim().to_string());
                return Err(why.unwrap_or_else(last).chars().take(300).collect());
            }
            Ok(None) => line(&last(), job.as_ref().map(Job::written).unwrap_or(0)),
            Err(e) => return Err(e.to_string()),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Strata's own installer, the way its makers give it: it checks what it downloads, and needs no administrator.
fn install_strata(log_dir: &Path, ctl: &Ctl) -> Result<PathBuf, String> {
    ctl.say("Installing Strata (about 64 MB)");
    let name = if cfg!(windows) { "install.ps1" } else { "install.sh" };
    let a = net::get(&format!("{STRATA_FEED}/{name}"), 0).map_err(|e| format!("Couldn't get Strata: {e}"))?;
    if a.status != 200 {
        return Err(format!("Couldn't get Strata: its page answered {}", a.status));
    }
    let script = log_dir.join(format!("strata-{name}"));
    std::fs::write(&script, a.text()?).map_err(|e| format!("couldn't write {}: {e}", script.display()))?;
    #[cfg(unix)]
    let mut cmd = Command::new("sh");
    #[cfg(unix)]
    cmd.arg(&script);
    #[cfg(windows)]
    let mut cmd = Command::new("powershell.exe");
    // the policy is lifted for this one run only; the user's PATH stays as it is
    #[cfg(windows)]
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script).env("STRATA_NO_PATH", "1").env_remove("PSModulePath");
    let r = watch(cmd, &log_dir.join("strata-install.log"), ctl, |_, _| {});
    let _ = std::fs::remove_file(&script);
    r.map_err(|e| if e == STOPPED { e } else { format!("Strata couldn't be installed: {e}") })?;
    crate::setup::strata().ok_or_else(|| "Strata's installer finished, but Strata isn't there".into())
}

/// Have Strata download a model, save it as a preset and start it.
pub fn get_big(b: &Big, port: u16, log_dir: &Path, ctl: &Ctl) -> Result<(), String> {
    let strata = match crate::setup::strata() {
        Some(p) => p,
        None => install_strata(log_dir, ctl)?,
    };
    ctl.say("Strata is getting ready");
    let mut cmd = crate::win::script(&strata);
    cmd.args(big_args(b, port));
    let mut meter = Meter::default();
    watch(cmd, &log_dir.join("strata-get.log"), ctl, |line, written| {
        let (done, note) = meter.read(line, written, b.bytes());
        if let Some(d) = done {
            ctl.done.store(d, Ordering::Relaxed);
        }
        ctl.say(&note);
    })
}

fn big_args(b: &Big, port: u16) -> Vec<String> {
    let port = port.to_string();
    ["launch", "--family", b.family, "--model", b.model, "--context", "32k", "--tune", "skip", "--port", &port, "--save-preset", b.key, "--no-tui", "--yes"].map(String::from).to_vec()
}

/// Strata writes a line every 10%, hours apart for a big model. In between, what its programs write to the disk says
/// how far it is, up to where the next line is due.
#[derive(Default)]
struct Meter {
    line: String,
    at: u64,
    written: u64,
}

impl Meter {
    /// (bytes done, words) for Strata's newest line; no words while it's simply downloading.
    fn read(&mut self, line: &str, written: u64, total: u64) -> (Option<u64>, String) {
        let line = line.trim_start_matches("[!]").trim();
        if line != self.line {
            self.line = line.to_string();
            self.written = written;
            if let Some((d, t)) = of_gb(line).filter(|x| x.1 > 0.0) {
                self.at = (d / t * total as f64) as u64;
            }
        }
        match of_gb(line) {
            // the model itself, not a small file beside it
            Some((_, t)) if t * 1e9 > total as f64 * 0.5 && !line.starts_with("Checking") => {
                let more = written.saturating_sub(self.written).min(total / 10);
                (Some((self.at + more).min(total)), String::new())
            }
            _ if line.is_empty() => (None, "Strata is getting ready".into()),
            _ => (None, line.chars().take(120).collect()),
        }
    }
}

// ---- speed ---------------------------------------------------------------------------------------

/// Speed over the last half minute, and the words for how a download is going.
#[derive(Default)]
pub struct Pace(std::collections::VecDeque<(Instant, u64)>);

impl Pace {
    pub fn text(&mut self, done: u64, total: u64) -> String {
        self.text_at(Instant::now(), done, total)
    }

    fn text_at(&mut self, now: Instant, done: u64, total: u64) -> String {
        if self.0.back().is_some_and(|b| b.1 > done) {
            self.0.clear();
        }
        self.0.push_back((now, done));
        while self.0.len() > 2 && now - self.0[0].0 > Duration::from_secs(30) {
            self.0.pop_front();
        }
        let gb = |b: u64| b as f64 / 1e9;
        let mut s = format!("{:.1} of {:.1} GB", gb(done), gb(total));
        let (t0, d0) = self.0[0];
        let secs = (now - t0).as_secs_f64();
        if secs >= 3.0 {
            let rate = (done - d0) as f64 / secs;
            if rate > 10_000.0 {
                let left = total.saturating_sub(done) as f64 / rate;
                s += &format!(" · {:.1} MB/s · ", rate / 1e6);
                s += &match left {
                    l if l < 90.0 => "about a minute left".to_string(),
                    l if l < 5400.0 => format!("about {:.0} min left", l / 60.0),
                    l => format!("about {:.1} hours left", l / 3600.0),
                };
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pick(label: &str) -> Plan {
        picks().into_iter().find(|p| p.label == label).unwrap()
    }

    #[test]
    fn suggests_the_biggest_that_fits_the_card() {
        let best = |v: f64, r: f64| best(&picks(), v, r).and_then(|k| picks().into_iter().find(|p| p.key == k)).map(|p| p.label);
        assert_eq!(best(24.0, 64.0).as_deref(), Some("Gemma 4 12B"));
        assert_eq!(best(12.0, 32.0).as_deref(), Some("Gemma 4 12B"));
        assert_eq!(best(8.0, 16.0).as_deref(), Some("Qwen3.5 9B")); // without its pictures file
        assert_eq!(best(6.0, 16.0).as_deref(), Some("Qwen3.5 4B"));
        assert_eq!(best(0.1, 16.0).as_deref(), Some("Gemma 4 E2B"));
        assert_eq!(best(0.1, 4.0), None);
    }

    #[test]
    fn says_how_each_fits() {
        assert_eq!(fit(&pick("Qwen3.5 9B"), 8.0, 16.0), ((0, "Fits your graphics card, without reading pictures"), true));
        assert_eq!(fit(&pick("Qwen3.5 9B"), 12.0, 16.0).0.0, 0);
        assert_eq!(fit(&pick("Gemma 4 26B"), 12.0, 32.0), ((0, "Fits, with part of it in RAM"), false));
        assert_eq!(fit(&pick("Gemma 4 26B"), 8.0, 16.0).0.0, 2);
        assert_eq!(fit(&pick("Gemma 4 12B"), 6.0, 16.0).0.0, 1);
        assert_eq!(layers_on_card(&pick("Gemma 4 12B"), 48, 24.0), 999);
        assert!((10..40).contains(&layers_on_card(&pick("Gemma 4 12B"), 48, 6.0)));
        assert_eq!(layers_on_card(&pick("Gemma 4 12B"), 48, 0.5), 0);
        assert_eq!(BIG.map(|b| b.fit(12.0, 32.0).0), [0, 0, 1]);
        assert_eq!(BIG.map(|b| b.fit(0.5, 64.0).0), [2, 2, 2]);
    }

    #[test]
    fn the_list_is_complete() {
        for p in picks() {
            assert!(p.all().all(|f| f.sha256.len() == 64 && f.size > 1 << 20 && f.url.starts_with("https://huggingface.co/") && f.url.ends_with(&f.name)), "{}", p.label);
        }
        assert!([Flavour::Cuda, Flavour::Vulkan].iter().all(|f| f.files().iter().all(|r| r.sha256.len() == 64 && r.url.contains(BUILD))));
    }

    #[test]
    fn reads_links() {
        let p = |t: &str| parse_link(t).map(|(r, v, f)| (r, v, f.unwrap_or_default()));
        let s = |a: &str, b: &str, c: &str| Some((a.to_string(), b.to_string(), c.to_string()));
        assert_eq!(p("unsloth/Qwen3.5-9B-GGUF"), s("unsloth/Qwen3.5-9B-GGUF", "main", ""));
        assert_eq!(p(" https://huggingface.co/a/b "), s("a/b", "main", ""));
        assert_eq!(p("https://huggingface.co/a/b/blob/main/sub/x-Q4_K_M.gguf?download=true"), s("a/b", "main", "x-Q4_K_M.gguf"));
        assert_eq!(p("hf.co/a/b/tree/v2"), s("a/b", "v2", ""));
        for bad in ["", "gemma", "https://evil.test/a/b", "https://huggingface.co/datasets/a/b", "../../x", "a/b/resolve/../x", "a/.."] {
            assert_eq!(p(bad), None, "{bad}");
        }
    }

    fn listing(files: &[(&str, u64)]) -> Value {
        let s: Vec<Value> = files.iter().map(|(n, z)| json!({ "rfilename": n, "lfs": { "sha256": "a".repeat(64), "size": z } })).collect();
        json!({ "sha": "b".repeat(40), "gated": false, "cardData": { "license": "mit" }, "pipeline_tag": "text-generation", "siblings": s })
    }

    #[test]
    fn lists_what_a_repo_offers() {
        let v = listing(&[
            ("README.md", 5), ("mmproj-F16.gguf", 90), ("mmproj-BF16.gguf", 91), ("MTP/dflash-X.gguf", 9), ("X-35B-A3B-Q8_0.gguf", 800),
            ("Q4/X-35B-A3B-Q4-00002-of-00002.gguf", 100), ("Q4/X-35B-A3B-Q4-00001-of-00002.gguf", 200), ("Q5/X-Q5-00001-of-00003.gguf", 1), ("my model.gguf", 50),
        ]);
        let l = variants("o/X-35B-A3B-GGUF", &v, None).unwrap();
        assert_eq!(l.iter().map(|p| p.key.as_str()).collect::<Vec<_>>(), ["my-model", "X-35B-A3B-Q4", "X-35B-A3B-Q8_0"]);
        assert_eq!(l[1].files.iter().map(|f| f.size).collect::<Vec<_>>(), [200, 100]);
        assert_eq!(l[0].files[0].url, format!("https://huggingface.co/o/X-35B-A3B-GGUF/resolve/{}/my%20model.gguf", "b".repeat(40)));
        assert!(l.iter().all(|p| p.moe && p.license == "mit" && p.mmproj.as_ref().unwrap().name == "mmproj-BF16.gguf"));
        // a link to one file: just that one
        assert_eq!(variants("o/x", &v, Some("my model.gguf")).unwrap().len(), 1);
        assert_eq!(variants("o/x", &v, Some("X-35B-A3B-Q4-00002-of-00002.gguf")).unwrap()[0].key, "X-35B-A3B-Q4");
        let mut gated = v.clone();
        gated["gated"] = json!("auto");
        assert!(variants("o/x", &gated, None).unwrap_err().contains("terms"));
        let mut image = v.clone();
        image["pipeline_tag"] = json!("text-to-image");
        assert!(variants("o/x", &image, None).is_err());
        assert!(variants("o/x", &listing(&[("x.safetensors", 5)]), None).is_err());
    }

    #[test]
    fn a_hostile_name_stays_in_its_folder() {
        let l = variants("o/x", &listing(&[("a/..\\..\\evil.gguf", 5), ("...gguf", 6), ("C:\\x.gguf", 7)]), None).unwrap();
        for p in &l {
            assert!(!p.key.is_empty() && !p.key.contains(['\\', '/', ':']) && p.key != "..", "{:?}", p.key);
            assert!(p.files.iter().all(|f| !f.name.contains(['\\', '/', ':'])));
        }
    }

    #[test]
    fn picks_the_llama_build_for_the_card() {
        assert_eq!(nvidia_version_on_windows("32.0.16.2147"), Some(621.47));
        #[cfg(unix)]
        {
            assert_eq!((nvidia_version("580.95.05"), nvidia_version("610.47"), nvidia_version("")), (Some(580.95), Some(610.47), None));
            // CUDA only where its libraries are
            let cuda = if crate::linux::dl::there("libcublas.so.13") { Flavour::Cuda } else { Flavour::Vulkan };
            assert_eq!(Flavour::for_card("NVIDIA GeForce RTX 3060", "580.95.05"), cuda);
            assert_eq!(Flavour::for_card("NVIDIA GeForce RTX 3060", "570.10"), Flavour::Vulkan);
        }
        #[cfg(windows)]
        assert_eq!(Flavour::for_card("NVIDIA GeForce RTX 3060", "32.0.16.2147"), Flavour::Cuda);
        assert_eq!(Flavour::for_card("NVIDIA GeForce RTX 3060", "31.0.15.3179"), Flavour::Vulkan); // 531.79
        assert_eq!(Flavour::for_card("NVIDIA GeForce GTX 1080", "32.0.16.2147"), Flavour::Vulkan);
        assert_eq!(Flavour::for_card("AMD Radeon RX 7800 XT", "32.0.16.2147"), Flavour::Vulkan);
        assert_eq!(Flavour::for_card("", ""), Flavour::Vulkan);
    }

    #[test]
    fn unpacks_and_only_keeps_what_works() {
        let exe = crate::llama::server_exe("".as_ref());
        // a user name with letters outside the code page
        let root = std::env::temp_dir().join(format!("qt-eng-Zoë-林-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        // (Linux' archives have a folder around everything)
        let inside = if cfg!(windows) { exe.clone() } else { std::path::Path::new("llama-b1").join(&exe) };
        std::fs::create_dir_all(src.join(&inside).parent().unwrap()).unwrap();
        std::fs::write(src.join(&inside), "x").unwrap();
        let (tar, how) = if cfg!(windows) { (r"C:\Windows\System32\tar.exe", "-cf") } else { ("tar", "-czf") };
        let tar = Command::new(tar).args(if cfg!(windows) { &["-a"][..] } else { &[] }).args([how, "../e.zip"]).arg(&inside).current_dir(&src).status().unwrap();
        assert!(tar.success());
        let data = std::fs::read(root.join("e.zip")).unwrap();
        let mut h = net::Sha256::new();
        h.add(&data);
        let (url, asked) = net::tests::serve(data.clone(), usize::MAX, true);
        let f = [Remote { url, name: "e.zip".into(), size: data.len() as u64, sha256: h.hex() }];
        let ctl = Ctl::default();
        assert!(install(&root, "one", &f, 0, &ctl, |_| Err("no".into())).is_err());
        assert!(!root.join("one").exists() && !root.join("one.new").exists());
        let dir = install(&root, "one", &f, 0, &ctl, |_| Ok(())).unwrap();
        assert!(dir.join(&exe).is_file() && !root.join("downloads").exists());
        assert_eq!(asked.lock().unwrap().len(), 1, "the zip from the failed try was used again");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn follows_strata_between_its_lines() {
        assert_eq!(of_gb("Downloading the model: 1.2 of 28.1 GB"), Some((1.2, 28.1)));
        assert_eq!(of_gb("Loading the model"), None);
        assert_eq!(of_gb("2 of 3 checks"), None);
        let gb = 1_000_000_000u64;
        let mut m = Meter::default();
        assert_eq!(m.read("    Preparing", 0, 28 * gb), (None, "Preparing".into()));
        assert_eq!(m.read("Downloading the model: 2.8 of 28.0 GB", 5 * gb, 28 * gb), (Some(2_800_000_000), "".into()));
        assert_eq!(m.read("Downloading the model: 2.8 of 28.0 GB", 6 * gb, 28 * gb), (Some(3_800_000_000), "".into()));
        // never past where the next line is due
        assert_eq!(m.read("Downloading the model: 2.8 of 28.0 GB", 60 * gb, 28 * gb), (Some(5_600_000_000), "".into()));
        assert_eq!(m.read("Downloading the picture reader: 0.1 of 0.9 GB", 60 * gb, 28 * gb).0, None);
    }

    #[test]
    fn a_stopped_program_ends_with_what_it_started() {
        let log = std::env::temp_dir().join(format!("qt-watch-{}.log", std::process::id()));
        let ctl = Ctl::default();
        let shell = |windows: &str, linux: &str| {
            let mut c = Command::new(if cfg!(windows) { "cmd.exe" } else { "sh" });
            if cfg!(windows) { c.args(["/d", "/c", windows]) } else { c.args(["-c", linux]) };
            c
        };
        let cmd = shell("echo hello& ping -n 30 127.0.0.1 >nul", "echo hello; sleep 30");
        let t = Instant::now();
        let mut seen = String::new();
        let r = watch(cmd, &log, &ctl, |l, _| {
            seen = l.to_string();
            if l == "hello" {
                ctl.stop.store(true, Ordering::Relaxed);
            }
        });
        assert_eq!((r.unwrap_err().as_str(), seen.as_str()), (STOPPED, "hello"));
        assert!(t.elapsed() < Duration::from_secs(10));
        let bad = shell("echo [X] No room& echo bye& exit 3", "echo '[X] No room'; echo bye; exit 3");
        assert_eq!(watch(bad, &log, &Ctl::default(), |_, _| {}).unwrap_err(), "No room");
        let _ = std::fs::remove_file(&log);
    }

    #[test]
    fn says_how_long_is_left() {
        let mut p = Pace::default();
        let t = Instant::now();
        assert_eq!(p.text_at(t, 0, 6_000_000_000), "0.0 of 6.0 GB");
        assert_eq!(p.text_at(t + Duration::from_secs(10), 30_000_000, 6_000_000_000), "0.0 of 6.0 GB · 3.0 MB/s · about 33 min left");
    }
}

/// Against the real servers: `cargo test get::live -- --ignored`. Reads a listing and the last bytes of a few files;
/// saves nothing.
#[cfg(test)]
mod live {
    use super::*;

    #[test]
    #[ignore]
    fn the_real_files_are_still_there() {
        let mut all: Vec<Remote> = picks().iter().flat_map(|p| p.all().cloned().collect::<Vec<_>>()).collect();
        all.extend(Flavour::Cuda.files());
        all.extend(Flavour::Vulkan.files());
        let checks: Vec<_> = all.into_iter().map(|f| std::thread::spawn(move || {
            let mut a = net::get(&f.url, f.size - 1000).unwrap();
            let (mut buf, mut n) = ([0u8; 4096], 0);
            loop {
                match a.read(&mut buf).unwrap() { 0 => break, k => n += k }
            }
            println!("{} {} {n}", a.status, f.name);
            assert_eq!((a.status, a.from, n), (206, Some(f.size - 1000), 1000), "{}", f.url);
        })).collect();
        assert!(checks.into_iter().map(|c| c.join().is_ok()).fold(true, |a, b| a && b));
    }

    #[test]
    #[ignore]
    fn a_real_link() {
        let l = look("https://huggingface.co/unsloth/Qwen3.5-4B-GGUF").unwrap();
        let p = l.iter().find(|p| p.key == "Qwen3.5-4B-Q4_K_M").unwrap();
        let mine = picks().into_iter().find(|p| p.label == "Qwen3.5 4B").unwrap();
        assert_eq!((p.files[0].sha256.as_str(), p.files[0].size, p.mmproj.as_ref().unwrap().name.as_str()), (mine.files[0].sha256.as_str(), mine.files[0].size, "mmproj-BF16.gguf"));
        assert!(look("https://huggingface.co/unsloth/Qwen4-35B-A3B-GGUF").unwrap().iter().any(|p| p.key == "Qwen4-35B-A3B-UD-Q4_K_M" && p.files.len() == 2 && p.moe));
        assert!(look("nobody-has-this/one-here").is_err());
        let a = net::get(&format!("{STRATA_FEED}/install.ps1"), 0).unwrap();
        assert!(a.status == 200 && a.text().unwrap().contains("STRATA_NO_PATH"));
    }

    /// The llama.cpp that's installed here, by QWK_LLAMA.
    #[test]
    #[ignore]
    fn the_check_works_on_a_real_one() {
        let dir = PathBuf::from(std::env::var("QWK_LLAMA").unwrap());
        works(&dir, Flavour::Cuda).unwrap();
        let (name, gib, driver) = crate::sys::gpu_card().unwrap();
        println!("{name} {gib} {driver} {:?} runtime {}", Flavour::for_card(&name, &driver), has_runtime());
    }
}
