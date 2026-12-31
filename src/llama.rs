//! llama.cpp's `llama-server`: the tray's second kind of server, for GGUF models Strata doesn't run.
//!
//! The tray starts it with no window and keeps its process id in `logs\llama-<name>.pid`. Stop and unload both end
//! that process: llama-server has no "unload but stay up", and ending it frees its VRAM and its RAM prompt cache.
//! It's started with no slot-save path and no disk prompt cache (and their environment variables cleared), so it
//! can't write conversations to disk.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use crate::config::LlamaModel;
use crate::strata::{Metrics, Req, Server, raw};

const NO_WINDOW: u32 = 0x0800_0000; // CREATE_NO_WINDOW

pub fn server_exe(dir: &Path) -> PathBuf {
    dir.join(if cfg!(windows) { "llama-server.exe" } else { "llama-server" })
}

/// 200: ready; 503: up, still loading the model.
pub fn health(port: u16) -> Server {
    match raw(port, "GET", "/health", None, Duration::from_millis(1500)) {
        Some((200, _)) => Server::Ready,
        Some((503, _)) => Server::Unloaded,
        _ => Server::Down,
    }
}

fn pid_file(log_dir: &Path, name: &str) -> PathBuf {
    let slug: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    log_dir.join(format!("llama-{slug}.pid"))
}

/// The command line for a model (also shown in the log).
pub fn args(m: &LlamaModel) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-m".into(), m.gguf.display().to_string(),
        "-c".into(), m.ctx.to_string(),
        "-ngl".into(), m.gpu_layers.to_string(),
        "--host".into(), "127.0.0.1".into(),
        "--port".into(), m.port.to_string(),
        "--alias".into(), m.name.clone(),
        "--metrics".into(),
        "--jinja".into(),
    ];
    if m.cpu_moe {
        // experts in RAM, the rest on the GPU: how a big MoE fits 12 GB. Some layers' only (the first N), or all
        if m.cpu_moe_layers > 0 {
            a.extend(["--n-cpu-moe".into(), m.cpu_moe_layers.to_string()]);
        } else {
            a.push("--cpu-moe".into());
        }
    }
    a.extend(m.args.iter().cloned());
    a
}

/// Start llama-server for `m` (returns at once; it loads in the background, /health says 503 until ready).
pub fn start(dir: &Path, m: &LlamaModel, log_dir: &Path) -> Result<(), String> {
    use crate::win::CommandExt;
    let exe = server_exe(dir);
    if !exe.is_file() {
        return Err(format!("{} isn't there", exe.display()));
    }
    if !m.gguf.is_file() {
        return Err(format!("{} isn't there", m.gguf.display()));
    }
    let args = args(m);
    let log_path = log_dir.join("llama.log");
    let _ = std::fs::write(&log_path, format!("> llama-server {}\n", args.join(" ")));
    let file = std::fs::OpenOptions::new().append(true).open(&log_path).map_err(|e| e.to_string())?;
    let child = std::process::Command::new(&exe)
        .args(&args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(file.try_clone().map_err(|e| e.to_string())?)
        .stderr(file)
        .creation_flags(NO_WINDOW)
        // nothing may switch on llama-server's disk caches from the environment: chats stay in memory only
        .env_remove("LLAMA_ARG_CACHE_DISK")
        .env_remove("LLAMA_ARG_SLOT_SAVE_PATH")
        .spawn()
        .map_err(|e| format!("couldn't run llama-server: {e}"))?;
    let _ = std::fs::write(pid_file(log_dir, &m.name), child.id().to_string());
    // up (loading) within a few seconds, or it failed: its log says why
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(250));
        if health(m.port) != Server::Down {
            return Ok(());
        }
        if !alive(child.id()) {
            return Err(last_line(&log_path));
        }
    }
    Ok(())
}

/// End the llama-server the tray started for `name`.
pub fn stop(log_dir: &Path, name: &str, port: u16) -> Result<(), String> {
    let pf = pid_file(log_dir, name);
    let pid = std::fs::read_to_string(&pf).ok().and_then(|s| s.trim().parse::<u32>().ok());
    let ended = pid.map(kill).unwrap_or(false);
    let _ = std::fs::remove_file(&pf);
    for _ in 0..40 {
        if health(port) == Server::Down {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if ended {
        Ok(())
    } else {
        Err(format!("Something else is serving port {port}, not a llama-server the tray started."))
    }
}

/// When the tray started this model's server (for Uptime).
pub fn started(log_dir: &Path, name: &str) -> Option<f64> {
    let t = std::fs::metadata(pid_file(log_dir, name)).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64())
}

fn last_line(log: &Path) -> String {
    std::fs::read_to_string(log)
        .ok()
        .and_then(|s| s.lines().rev().find(|l| !l.trim().is_empty()).map(str::to_string))
        .unwrap_or_else(|| "llama-server stopped".into())
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    crate::linux::proc::runs(pid) && crate::sys::process_name(pid).as_deref() == Some("llama-server")
}

/// End `pid` if it is a llama-server (a stale pid file must not end some other program).
#[cfg(unix)]
fn kill(pid: u32) -> bool {
    alive(pid) && crate::linux::proc::kill(pid)
}

#[cfg(windows)]
fn image_is_llama(h: windows_sys::Win32::Foundation::HANDLE) -> bool {
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 };
    ok
        && String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase().ends_with(r"\llama-server.exe")
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return false;
        }
        let r = WaitForSingleObject(h, 0) == WAIT_TIMEOUT && image_is_llama(h);
        CloseHandle(h);
        r
    }
}

#[cfg(windows)]
/// End `pid` if it is a llama-server (a stale pid file must not end some other program).
fn kill(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return false;
        }
        let ok = image_is_llama(h) && TerminateProcess(h, 0) != 0;
        if ok {
            WaitForSingleObject(h, 10_000);
        }
        CloseHandle(h);
        ok
    }
}

/// What the last reading saw, to turn llama-server's running totals into one entry per finished request.
#[derive(Default)]
struct Totals {
    port: u16,
    predicted: f64,
    predicted_s: f64,
    prompt: f64,
    count: i64,
    requests: Vec<Req>,
}

static TOTALS: Mutex<Option<Totals>> = Mutex::new(None);

/// `name value` lines of Prometheus text, by name (without the `llamacpp:` prefix).
fn prom(text: &str) -> std::collections::HashMap<String, f64> {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let (k, v) = l.rsplit_once(' ')?;
            let k = k.split('{').next()?.trim();
            Some((k.strip_prefix("llamacpp:").unwrap_or(k).to_string(), v.trim().parse().ok()?))
        })
        .collect()
}

/// GET /metrics (needs --metrics) and /slots: speed, context and request counts in Strata's shapes.
pub fn metrics(port: u16) -> Option<Metrics> {
    let (code, text) = raw(port, "GET", "/metrics", None, Duration::from_secs(2))?;
    if code != 200 {
        return None;
    }
    let slots = raw(port, "GET", "/slots", None, Duration::from_secs(2))
        .and_then(|(c, t)| (c == 200).then(|| serde_json::from_str::<serde_json::Value>(&t).ok()).flatten());
    Some(parse(&text, slots.as_ref(), port, now()))
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn parse(text: &str, slots: Option<&serde_json::Value>, port: u16, now: f64) -> Metrics {
    let p = prom(text);
    let get = |k: &str| p.get(k).copied().unwrap_or(0.0);
    // the slot at work, else the one that served last (highest task id)
    let slot = slots.and_then(|s| s.as_array()).and_then(|a| {
        a.iter().find(|s| s["is_processing"].as_bool() == Some(true)).or_else(|| a.iter().max_by_key(|s| s["id_task"].as_i64().unwrap_or(-1)))
    });
    let n_ctx = slot.and_then(|s| s["n_ctx"].as_u64());
    // n_prompt_tokens is the slot's whole cache: it already counts the tokens generated so far (adding n_decoded on
    // top read twice the real fill, e.g. 30K of a 20K context); n_decoded only covers it when it's larger
    let used = slot.and_then(|s| {
        s["n_past"].as_u64().or_else(|| {
            let cached = s["n_prompt_tokens"].as_u64()?;
            Some(cached.max(s["next_token"][0]["n_decoded"].as_u64().unwrap_or(0)))
        })
    });
    let processing = get("requests_processing") as i64;

    let mut guard = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
    let t = guard.get_or_insert_with(Totals::default);
    let (pred, pred_s, prompt) = (get("tokens_predicted_total"), get("tokens_predicted_seconds_total"), get("prompt_tokens_total"));
    if t.port != port || pred < t.predicted {
        // another server, or this one restarted: start counting again
        *t = Totals { port, predicted: pred, predicted_s: pred_s, prompt, ..Default::default() };
    } else if pred > t.predicted {
        let out = pred - t.predicted;
        let secs = pred_s - t.predicted_s;
        t.count += 1;
        t.requests.insert(0, Req {
            id: format!("llama-{}", t.count),
            decode_tok_s: (secs > 0.0).then(|| out / secs),
            hit_rate: None,
            file_mb: None,
            context: used.unwrap_or((prompt - t.prompt + out) as u64),
            output_tokens: out as u64,
            time: now,
            duration_s: secs,
        });
        t.requests.truncate(30);
        (t.predicted, t.predicted_s, t.prompt) = (pred, pred_s, prompt);
    }
    Metrics {
        live_tok_s: None,
        ctx_now: (processing > 0).then_some(used).flatten(),
        max_context: n_ctx,
        running: processing,
        queued: get("requests_deferred") as i64,
        total_requests: t.count,
        requests: t.requests.clone(),
        gpu: None,
        disk_read_mb: 0.0,
        started: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M1: &str = "# HELP llamacpp:prompt_tokens_total Number of prompt tokens processed.\n# TYPE llamacpp:prompt_tokens_total counter\nllamacpp:prompt_tokens_total 100\nllamacpp:tokens_predicted_total 50\nllamacpp:tokens_predicted_seconds_total 1\nllamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n";
    const M2: &str = "llamacpp:prompt_tokens_total 400\nllamacpp:tokens_predicted_total 250\nllamacpp:tokens_predicted_seconds_total 5\nllamacpp:requests_processing 0\nllamacpp:requests_deferred 1\n";

    /// The totals are one global: tests that read metrics take turns, or one resets what the other counts.
    static TURN: Mutex<()> = Mutex::new(());

    #[test]
    fn totals_become_requests() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let slots: serde_json::Value = serde_json::from_str(r#"[{"id":0,"id_task":7,"n_ctx":16384,"is_processing":false,"n_prompt_tokens":620,"next_token":[{"n_decoded":0}]},{"id":1,"id_task":-1,"n_ctx":16384,"is_processing":false}]"#).unwrap();
        let a = parse(M1, Some(&slots), 9999, 10.0);
        assert_eq!(a.max_context, Some(16384));
        assert_eq!(a.total_requests, 0, "the first reading only sets the baseline");
        let b = parse(M2, Some(&slots), 9999, 20.0);
        assert_eq!(b.total_requests, 1);
        assert_eq!(b.queued, 1);
        let r = &b.requests[0];
        assert_eq!(r.output_tokens, 200);
        assert_eq!(r.decode_tok_s, Some(50.0));
        assert_eq!(r.context, 620);
        assert_eq!(parse(M2, Some(&slots), 9999, 30.0).total_requests, 1, "no new tokens, no new request");
    }

    #[test]
    fn context_in_use_counts_generated_tokens_once() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        // seen live on b13435: a 186-token prompt that has thought 20,000 tokens; n_prompt_tokens already holds both
        let slots: serde_json::Value = serde_json::from_str(r#"[{"id":0,"id_task":3,"n_ctx":20480,"is_processing":true,"n_prompt_tokens":20186,"next_token":[{"n_decoded":20000,"n_remain":480}]}]"#).unwrap();
        let m = parse("llamacpp:requests_processing 1\n", Some(&slots), 9998, 1.0);
        assert_eq!(m.ctx_now, Some(20186), "not 40,186");
        assert_eq!(m.max_context, Some(20480));
    }

    #[test]
    fn command_line() {
        let m = LlamaModel { name: "small".into(), gguf: PathBuf::from(r"C:\m\a.gguf"), cpu_moe: true, ..Default::default() };
        let a = args(&m).join(" ");
        assert!(a.contains(r"-m C:\m\a.gguf") && a.contains("--host 127.0.0.1") && a.contains("--cpu-moe") && a.contains("--metrics"));
        assert!(!a.contains("slot-save"));
        // some layers' experts only: --n-cpu-moe instead
        let m = LlamaModel { cpu_moe_layers: 12, ..m };
        let a = args(&m).join(" ");
        assert!(a.contains("--n-cpu-moe 12") && !a.contains("--cpu-moe "));
        assert!(!args(&LlamaModel { cpu_moe: false, ..m }).join(" ").contains("cpu-moe"));
    }
}
