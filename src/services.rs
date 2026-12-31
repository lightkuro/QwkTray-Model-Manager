//! The voice and image servers: Breeze-TTS-2.cpp's breeze-server, audio.cpp's audiocpp_server (Drama 3) and ComfyUI.
//! The tray starts them with no window, on 127.0.0.1 only, and keeps their process ids in `logs\service-<id>.pid`.
//!
//! "Loaded" means the model is in memory: breeze-server and ComfyUI stay up and free their memory on unload
//! (POST /v1/unload, POST /free); audiocpp_server is ended instead.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::Service;
use crate::strata::raw;

const NO_WINDOW: u32 = 0x0800_0000; // CREATE_NO_WINDOW

fn pid_file(log_dir: &Path, id: &str) -> PathBuf {
    let slug: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    log_dir.join(format!("service-{slug}.pid"))
}

fn get_json(port: u16, path: &str, secs: u64) -> Option<(u16, Value)> {
    let (code, body) = raw(port, "GET", path, None, Duration::from_secs(secs))?;
    Some((code, serde_json::from_str(&body).unwrap_or(Value::Null)))
}

fn post_json(port: u16, path: &str, body: &str, secs: u64) -> Option<(u16, Value)> {
    let (code, body) = raw(port, "POST", path, Some(body), Duration::from_secs(secs))?;
    Some((code, serde_json::from_str(&body).unwrap_or(Value::Null)))
}

/// What a server says right now.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct State {
    pub up: bool,
    /// the model is in memory (ComfyUI: unknown from outside, so false; the gateway keeps track)
    pub loaded: bool,
    /// answering something
    pub busy: bool,
}

pub fn state(s: &Service) -> State {
    match s.backend.as_str() {
        "breeze" => match get_json(s.port, "/health", 2) {
            // 0.1.7 has no "loaded" (it loads at start and has no unload): up means loaded there
            Some((200, v)) => State { up: true, loaded: v["loaded"].as_bool().unwrap_or(true), busy: v["busy"].as_bool().unwrap_or(false) },
            Some(_) => State { up: true, ..Default::default() },
            None => State::default(),
        },
        "audiocpp" => match raw(s.port, "GET", "/health", None, Duration::from_secs(2)) {
            // lazy_load: the model loads with the first request and stays; up counts as loaded for the planner
            Some((200, _)) => State { up: true, loaded: true, busy: false },
            Some(_) => State { up: true, ..Default::default() },
            None => State::default(),
        },
        "comfy" => match get_json(s.port, "/queue", 2) {
            Some((200, v)) => {
                let running = v["queue_running"].as_array().map(|a| !a.is_empty()).unwrap_or(false);
                let pending = v["queue_pending"].as_array().map(|a| !a.is_empty()).unwrap_or(false);
                State { up: true, loaded: false, busy: running || pending }
            }
            Some(_) => State { up: true, ..Default::default() },
            None => State::default(),
        },
        k @ (crate::image_apps::SWARM | crate::image_apps::OPENAI) => crate::image_apps::state(k, s.port),
        _ => State::default(),
    }
}

/// audio.cpp reads its models and options from a config file: written next to the tray's logs at each start.
fn audiocpp_config(s: &Service, log_dir: &Path) -> Result<PathBuf, String> {
    let dir = log_dir.parent().unwrap_or(log_dir).join("services");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{}.json", s.id));
    let mut session = serde_json::Map::new();
    // the server takes the MoE options with a "moe_" prefix (model_specs\fish_drama3.json lists them without);
    // unknown keys are ignored silently, so a wrong name just leaves the default of 4 layers on the CPU
    if s.cpu_expert_layers > 0 {
        session.insert("moe_cpu_expert_layers".into(), json!(s.cpu_expert_layers));
        // the experts kept on the CPU are read from the GGUF's mapping instead of copied into private RAM
        session.insert("moe_cpu_expert_mmap".into(), json!(true));
    }
    let drama = s.family.is_empty() || s.family == "fish_drama3";
    if drama {
        // long takes on a 12 GB card: decode in windows so the decoder fits beside the model
        session.insert("codec_window_frames".into(), json!(32));
        session.insert("context_length".into(), json!(2048));
    }
    let hears = s.kind == "hearing";
    let cfg = json!({
        "host": "127.0.0.1",
        "port": s.port,
        "backend": if s.on_cpu() { "cpu" } else { "cuda" },
        "threads": 8,
        "lazy_load": true,
        "max_loaded_models": 1,
        "idle_unload_ms": 0,
        "ui": false,
        "models": [{
            "id": s.id,
            "family": if drama { "fish_drama3" } else { &s.family },
            "path": s.model,
            "task": if hears { "asr" } else { "tts" },
            "mode": if hears { "offline" } else { "streaming" },
            "session_options": session,
        }]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap_or_default()).map_err(|e| e.to_string())?;
    Ok(path)
}

/// ComfyUI keeps its models in Comfy Desktop's shared folder: tell a headless start where that is.
fn comfy_paths_file(log_dir: &Path) -> Option<PathBuf> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let shared = local.join(r"Comfy-Desktop\ComfyUI-Shared");
    if !shared.is_dir() {
        return None;
    }
    let dir = log_dir.parent().unwrap_or(log_dir).join("services");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("comfy-extra-model-paths.yaml");
    let m = shared.join("models");
    let mut y = format!("comfy_desktop:\n  base_path: '{}'\n  is_default: true\n", m.display());
    for sub in ["checkpoints", "clip", "clip_vision", "configs", "controlnet", "diffusion_models", "embeddings", "loras", "text_encoders",
                "unet", "upscale_models", "vae", "vae_approx", "model_patches", "latent_upscale_models", "style_models", "hypernetworks",
                "photomaker", "gligen", "diffusers", "audio_encoders"] {
        y += &format!("  {sub}: '{sub}/'\n");
    }
    std::fs::write(&path, y).ok()?;
    Some(path)
}

/// The command line for a server.
pub fn args(s: &Service, log_dir: &Path) -> Result<Vec<String>, String> {
    let port = s.port.to_string();
    let mut a: Vec<String> = match s.backend.as_str() {
        "breeze" => vec![
            s.model.display().to_string(),
            "--host".into(), "127.0.0.1".into(),
            "--port".into(), port,
            "--ws-port".into(), "-1".into(),
        ],
        "audiocpp" => vec!["--config".into(), audiocpp_config(s, log_dir)?.display().to_string()],
        "comfy" => {
            let mut a = vec![
                s.model.join("main.py").display().to_string(),
                "--listen".into(), "127.0.0.1".into(),
                "--port".into(), port,
                "--disable-auto-launch".into(),
            ];
            if let Some(p) = comfy_paths_file(log_dir) {
                a.extend(["--extra-model-paths-config".into(), p.display().to_string()]);
            }
            if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                let shared = PathBuf::from(local).join(r"Comfy-Desktop\ComfyUI-Shared");
                if shared.is_dir() {
                    a.extend(["--input-directory".into(), shared.join("input").display().to_string()]);
                    a.extend(["--output-directory".into(), shared.join("output").display().to_string()]);
                }
            }
            a
        }
        other => return Err(format!("unknown server kind {other}")),
    };
    a.extend(s.args.iter().cloned());
    Ok(a)
}

/// The voices saved for a voice server, with their descriptions. A server that's down isn't started for it: Breeze keeps
/// each one as a file in its voices folder.
pub fn voices(s: &Service) -> Vec<(String, String)> {
    if s.backend != "breeze" {
        return vec![]; // audio.cpp has no saved voices
    }
    if let Some((200, v)) = get_json(s.port, "/v1/voices", 3) {
        return v
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["saved"].as_bool() != Some(false))
            .filter_map(|v| Some((v["id"].as_str()?.to_string(), v["description"].as_str().unwrap_or("").to_string())))
            .collect();
    }
    let dir = s.args.iter().position(|a| a == "--voices-dir").and_then(|i| s.args.get(i + 1)).map(PathBuf::from);
    let dir = dir.or_else(|| s.exe.parent().map(|p| p.join("voices"))).unwrap_or_default();
    let mut v: Vec<(String, String)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("breeze")))
        .filter_map(|p| Some((p.file_stem()?.to_string_lossy().to_string(), String::new())))
        .collect();
    v.sort();
    v
}

/// Start the server (returns once it answers, or after `wait`).
pub fn start(s: &Service, log_dir: &Path, wait: Duration) -> Result<(), String> {
    use crate::win::CommandExt;
    if state(s).up {
        return Ok(());
    }
    if s.external {
        return if s.startable() { start_app(s, log_dir) } else { Err(format!("{} isn't running: start it, or pick its start file in Settings › Models", name(s))) };
    }
    if !s.available() {
        return Err(format!("{} isn't installed ({} / {})", s.id, s.exe.display(), s.model.display()));
    }
    let args = args(s, log_dir)?;
    let log_path = log_dir.join(format!("service-{}.log", s.id));
    let _ = std::fs::write(&log_path, format!("> {} {}\n", s.exe.display(), args.join(" ")));
    let file = std::fs::OpenOptions::new().append(true).open(&log_path).map_err(|e| e.to_string())?;
    let cwd = if s.backend == "comfy" { s.model.clone() } else { s.exe.parent().map(Path::to_path_buf).unwrap_or_default() };
    let child = std::process::Command::new(&s.exe)
        .args(&args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(file.try_clone().map_err(|e| e.to_string())?)
        .stderr(file)
        .creation_flags(NO_WINDOW)
        .spawn()
        .map_err(|e| format!("couldn't run {}: {e}", s.exe.display()))?;
    keep_pid(s, log_dir, child.id());
    crate::log(&format!("service {} started (pid {})", s.id, child.id()));
    let until = std::time::Instant::now() + wait;
    while std::time::Instant::now() < until {
        if state(s).up {
            return Ok(());
        }
        if !alive(child.id(), &program(s)) {
            return Err(format!("{} stopped while starting: {}", s.id, last_line(&log_path)));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!("{} didn't answer within {} s", s.id, wait.as_secs()))
}

fn name(s: &Service) -> &str {
    if s.label.is_empty() { &s.id } else { &s.label }
}

/// The program its process is: a .bat or .cmd runs in cmd.exe.
fn program(s: &Service) -> PathBuf {
    if !s.external {
        return s.exe.clone();
    }
    match s.start_file.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()) {
        Some(e) if cfg!(windows) && (e == "bat" || e == "cmd") => PathBuf::from("cmd.exe"),
        _ => s.start_file.clone(),
    }
}

/// Remember the process, with the time it started: Windows gives process ids out again.
fn keep_pid(s: &Service, log_dir: &Path, pid: u32) {
    let _ = std::fs::write(pid_file(log_dir, &s.id), format!("{pid} {}", crate::sys::started_at(pid).unwrap_or(0)));
}

fn read_pid(s: &Service, log_dir: &Path) -> Option<u32> {
    let t = std::fs::read_to_string(pid_file(log_dir, &s.id)).ok()?;
    let mut p = t.split_whitespace();
    let pid = p.next()?.parse::<u32>().ok()?;
    match p.next().and_then(|x| x.parse::<u64>().ok()) {
        Some(at) => (crate::sys::started_at(pid) == Some(at)).then_some(pid),
        None => (!s.external).then_some(pid), // written by an older tray
    }
}

/// The jobs (Windows' groups of processes) of the apps the tray started: everything an app started is in its job, so
/// closing it leaves nothing behind.
static JOBS: std::sync::Mutex<Option<std::collections::HashMap<String, isize>>> = std::sync::Mutex::new(None);

/// Run the user's own start file for an app, with no window, and wait until it can be used. Its first start may build
/// or update the app, so it gets a while.
fn start_app(s: &Service, log_dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    use std::os::windows::io::AsRawHandle;
    use crate::win::CommandExt;
    #[cfg(windows)]
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
    let args = if s.args.is_empty() { crate::image_apps::start_args(&s.backend) } else { s.args.clone() };
    let log_path = log_dir.join(format!("service-{}.log", s.id));
    let _ = std::fs::write(&log_path, format!("> {} {}\n", s.start_file.display(), args.join(" ")));
    let file = std::fs::OpenOptions::new().append(true).open(&log_path).map_err(|e| e.to_string())?;
    let mut child = std::process::Command::new(&s.start_file)
        .args(&args)
        .current_dir(s.start_file.parent().map(Path::to_path_buf).unwrap_or_default())
        .stdin(std::process::Stdio::null()) // a "press any key" at its end doesn't wait
        .stdout(file.try_clone().map_err(|e| e.to_string())?)
        .stderr(file)
        .creation_flags(NO_WINDOW)
        .spawn()
        .map_err(|e| format!("couldn't run {}: {e}", s.start_file.display()))?;
    // (on Linux: the process everything else it starts is under)
    #[cfg(unix)]
    JOBS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(s.id.clone(), child.id() as isize);
    #[cfg(windows)]
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if !job.is_null() && AssignProcessToJobObject(job, child.as_raw_handle() as _) != 0 {
            let old = JOBS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(s.id.clone(), job as isize);
            if let Some(o) = old {
                windows_sys::Win32::Foundation::CloseHandle(o as _);
            }
        }
    }
    keep_pid(s, log_dir, child.id());
    crate::log(&format!("{} started with {} (pid {})", s.id, s.start_file.display(), child.id()));
    let until = std::time::Instant::now() + Duration::from_secs(600);
    let mut up = false;
    while std::time::Instant::now() < until {
        up = up || state(s).up;
        if up && !crate::image_apps::starting(&s.backend, s.port) {
            return Ok(());
        }
        // a start file may end after handing over to the app itself: only a failure counts
        if matches!(child.try_wait(), Ok(Some(c)) if !c.success()) && !up {
            return Err(format!("{} stopped while starting: {}", name(s), last_line(&log_path)));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!("{} didn't answer within 10 minutes", name(s)))
}

#[cfg(windows)]
/// From here on, Windows ends what's in the job when the tray lets go of it: quitting while an app is closing leaves
/// nothing behind.
fn end_with_us(job: isize) {
    use windows_sys::Win32::System::JobObjects::{
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    unsafe {
        let mut i: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        i.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(job as _, JobObjectExtendedLimitInformation, &i as *const _ as *const _, std::mem::size_of_val(&i) as u32);
    }
}

/// Close an app the tray started: ask it first, then end what's left of what the tray started.
fn stop_app(s: &Service, log_dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    use crate::win::CommandExt;
    #[cfg(windows)]
    use windows_sys::Win32::Foundation::CloseHandle;
    #[cfg(windows)]
    use windows_sys::Win32::System::JobObjects::TerminateJobObject;
    let pid = read_pid(s, log_dir).filter(|p| alive(*p, &program(s)));
    let job = JOBS.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|j| j.remove(&s.id));
    let _ = std::fs::remove_file(pid_file(log_dir, &s.id));
    if pid.is_none() && job.is_none() {
        return if state(s).up { Err(format!("{} is running but the tray didn't start it", name(s))) } else { Ok(()) };
    }
    #[cfg(windows)]
    if let Some(j) = job {
        end_with_us(j);
    }
    if crate::image_apps::close(&s.backend, s.port) {
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < until && (state(s).up || pid.is_some_and(|p| alive(p, &program(s)))) {
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    if let Some(j) = job {
        #[cfg(unix)]
        crate::linux::proc::end_tree(j as u32);
        #[cfg(windows)]
        unsafe {
            TerminateJobObject(j as _, 0);
            CloseHandle(j as _);
        }
    } else if let Some(p) = pid.filter(|p| alive(*p, &program(s))) {
        // started before the tray was last restarted: its process and the ones under it
        #[cfg(unix)]
        crate::linux::proc::end_tree(p);
        #[cfg(windows)]
        let _ = std::process::Command::new("taskkill").args(["/pid", &p.to_string(), "/t", "/f"]).creation_flags(NO_WINDOW).output();
    }
    crate::log(&format!("{} closed", s.id));
    Ok(())
}

/// Put the model in memory (starting the server if needed).
pub fn load(s: &Service, log_dir: &Path) -> Result<(), String> {
    let wait = Duration::from_secs(if s.backend == "comfy" { 180 } else { 120 });
    start(s, log_dir, wait)?;
    match s.backend.as_str() {
        // newer breeze-servers can unload and stay up: load it back
        "breeze" if !state(s).loaded => match post_json(s.port, "/v1/load", "{}", 300) {
            Some((200, _)) => Ok(()),
            Some((code, v)) => Err(v["error"].as_str().map(str::to_string).unwrap_or(format!("HTTP {code}"))),
            None => Err("breeze-server didn't answer".into()),
        },
        _ => Ok(()), // audio.cpp loads with the first request (lazy_load); ComfyUI with each workflow
    }
}

/// Free the model's memory.
pub fn unload(s: &Service, log_dir: &Path) -> Result<(), String> {
    match s.backend.as_str() {
        "breeze" => match post_json(s.port, "/v1/unload", "{}", 60) {
            Some((200, _)) => Ok(()),
            Some((409, _)) => Err("breeze is speaking; try again when it's done".into()),
            None => Ok(()),
            Some(_) => stop(s, log_dir), // 0.1.7: no unload, so end it
        },
        "comfy" => match post_json(s.port, "/free", r#"{"unload_models":true,"free_memory":true}"#, 60) {
            Some((200, _)) | None => Ok(()),
            Some((code, _)) => Err(format!("HTTP {code}")),
        },
        // no call to free the GPU: closing it does, when the tray may
        crate::image_apps::OPENAI if ours(s, log_dir) => stop(s, log_dir),
        k @ (crate::image_apps::SWARM | crate::image_apps::OPENAI) => crate::image_apps::free(k, s.port),
        _ => stop(s, log_dir),
    }
}

/// End the server if the tray started it.
pub fn stop(s: &Service, log_dir: &Path) -> Result<(), String> {
    if s.external {
        return stop_app(s, log_dir);
    }
    let pid = read_pid(s, log_dir);
    let _ = std::fs::remove_file(pid_file(log_dir, &s.id));
    match pid {
        Some(pid) if kill(pid, &s.exe) => {
            crate::log(&format!("service {} stopped", s.id));
            Ok(())
        }
        _ if !state(s).up => Ok(()),
        _ => Err(format!("{} is running but the tray didn't start it", s.id)),
    }
}

/// The process id of the server the tray started (while it runs).
pub fn pid(s: &Service, log_dir: &Path) -> Option<u32> {
    read_pid(s, log_dir).filter(|p| alive(*p, &program(s)))
}

/// The tray started this server and it's still running.
pub fn ours(s: &Service, log_dir: &Path) -> bool {
    pid(s, log_dir).is_some()
}

#[cfg(unix)]
fn alive(pid: u32, exe: &Path) -> bool {
    crate::linux::proc::is(pid, exe)
}

/// End `pid` only if it is still this server's program (a stale pid file mustn't end something else).
#[cfg(unix)]
fn kill(pid: u32, exe: &Path) -> bool {
    alive(pid, exe) && {
        crate::linux::proc::end_tree(pid);
        true
    }
}

fn last_line(log: &Path) -> String {
    std::fs::read_to_string(log)
        .ok()
        .and_then(|s| s.lines().rev().find(|l| !l.trim().is_empty()).map(str::to_string))
        .unwrap_or_default()
}

#[cfg(windows)]
fn image_matches(h: windows_sys::Win32::Foundation::HANDLE, exe: &Path) -> bool {
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 };
    ok && PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])).file_name().map(|n| n.to_ascii_lowercase())
        == exe.file_name().map(|n| n.to_ascii_lowercase())
}

#[cfg(windows)]
fn alive(pid: u32, exe: &Path) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return false;
        }
        let r = WaitForSingleObject(h, 0) == WAIT_TIMEOUT && image_matches(h, exe);
        CloseHandle(h);
        r
    }
}

#[cfg(windows)]
/// End `pid` only if it is still this server's program (a stale pid file mustn't end something else).
fn kill(pid: u32, exe: &Path) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return false;
        }
        let ok = image_matches(h, exe) && TerminateProcess(h, 0) != 0;
        if ok {
            WaitForSingleObject(h, 10_000);
        }
        CloseHandle(h);
        ok
    }
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    /// A start file whose app starts another program: both end with the job, by closing it or by the tray going away.
    #[cfg(windows)]
    #[test]
    fn closing_leaves_nothing_behind() {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob};
        let dir = std::env::temp_dir().join(format!("qwktray job {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bat = dir.join("start it.bat");
        std::fs::write(&bat, "@echo off\r\nping -n 40 127.0.0.1 >nul\r\n").unwrap();
        let mut c = std::process::Command::new(&bat).creation_flags(NO_WINDOW).spawn().unwrap();
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            assert!(AssignProcessToJobObject(job, c.as_raw_handle() as _) != 0);
            let mut inside = 0;
            IsProcessInJob(c.as_raw_handle() as _, job, &mut inside);
            assert!(inside != 0);
            std::thread::sleep(Duration::from_millis(400));
            assert!(c.try_wait().unwrap().is_none(), "still running");
            end_with_us(job as isize);
            windows_sys::Win32::Foundation::CloseHandle(job); // as when the tray's process ends
        }
        let t = std::time::Instant::now();
        while c.try_wait().unwrap().is_none() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(c.try_wait().unwrap().is_some(), "ended with the job");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
