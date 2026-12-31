//! How fast a model answers with a small context: its server is started with an 8K one, writes a little, and is stopped
//! again. Kept as the model's own yardstick, so an answer slowed down by a large context shows as such.
//!
//! Strata keeps the context it's started with in the preset's files. They're copied first and put back after, also at the
//! tray's next start if it was closed in the middle.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::LlamaModel;
use crate::engine::{self, Engine, Own, Tools};
use crate::gateway;
use crate::strata::{self, Server};

pub const CTX: u32 = 8192;

/// What a test found, kept in the settings by model.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Tested {
    pub tok_s: f64,
    /// 2026-12-22
    pub on: String,
    /// the model's own settings then (see `setup_of`): changed since, it doesn't say much any more
    pub setup: String,
}

#[derive(Clone)]
pub enum Model {
    /// one the tray starts itself
    Own(Own),
    /// its launch file, `<name>.json`
    Strata { name: String, port: u16, launch: PathBuf },
}

impl Model {
    fn port(&self) -> u16 {
        match self {
            Model::Own(m) => m.port(),
            Model::Strata { port, .. } => *port,
        }
    }
    fn health(&self) -> Server {
        match self {
            Model::Own(m) => m.health(),
            Model::Strata { port, .. } => strata::health(*port),
        }
    }
}

/// What besides the context makes a model faster or slower.
pub fn setup_of(m: &Own) -> String {
    match m {
        Own::Llama(LlamaModel { cpu_moe, cpu_moe_layers, args, .. }) => format!("{cpu_moe}|{cpu_moe_layers}|{}", args.join(" ")),
        Own::Basalt(m) => format!("{}|{}|{}|{}", m.kv, m.drafter, m.vision, Value::Object(m.options.clone())),
    }
}

/// Test `model` (tokens a second). `running`: the model that's up now; it's stopped first and stays stopped.
pub fn run(t: &Tools, model: &Model, running: Option<&Model>) -> Result<f64, String> {
    if let Some(r) = running {
        stop(t, r)?;
    }
    if model.health() != Server::Down {
        return Err(format!("something else is using port {}", model.port()));
    }
    let kept = Kept::keep(t, model)?;
    let r = start(t, model).and_then(|_| measure(model));
    let stopped = stop(t, model);
    kept.put_back()?;
    let speed = r?;
    stopped?;
    Ok(speed)
}

fn stop(t: &Tools, m: &Model) -> Result<(), String> {
    match m {
        Model::Own(m) => m.stop(&t.log_dir),
        Model::Strata { name, port, .. } => {
            let (ok, last) = strata::run(&t.strata, &["launch", "--stop", "--preset", name], &t.log_dir, "stop");
            if ok || strata::health(*port) == Server::Down { Ok(()) } else { Err(last) }
        }
    }
}

fn start(t: &Tools, m: &Model) -> Result<(), String> {
    match m {
        Model::Own(m) => {
            m.clone().with_ctx(CTX).start(t)?;
            let until = Instant::now() + Duration::from_secs(300);
            while Instant::now() < until {
                match m.health() {
                    Server::Ready => return Ok(()),
                    Server::Down => return Err(format!("{} stopped while loading", m.engine().name())),
                    Server::Unloaded => std::thread::sleep(Duration::from_millis(300)),
                }
            }
            Err("it took over 5 minutes to load".into())
        }
        Model::Strata { name, port, .. } => {
            let (ctx, p) = (CTX.to_string(), port.to_string());
            let (ok, last) = strata::run(&t.strata, &["launch", "--preset", name, "--no-tui", "--port", &p, "--context", &ctx], &t.log_dir, "start");
            if !ok && strata::health(*port) == Server::Down {
                return Err(last);
            }
            if strata::health(*port) == Server::Ready { Ok(()) } else { strata::load(*port) }
        }
    }
}

/// The better of two answers, after a short one to warm up (Strata fills its expert cache as it goes).
fn measure(m: &Model) -> Result<f64, String> {
    say(m, 48)?;
    Ok(say(m, 256)?.max(say(m, 256)?))
}

fn say(m: &Model, tokens: u32) -> Result<f64, String> {
    let mut ask = json!({
        "messages": [{ "role": "user", "content": "Explain in plain words, in about 400 words, how a bicycle stays upright and how its gears work." }],
        "max_tokens": tokens, "temperature": 0.7, "stream": false, "cache_prompt": false,
    });
    if let Model::Own(o @ Own::Basalt(_)) = m {
        ask["model"] = json!(o.name()); // it answers to that name only
    }
    let (code, body) = gateway::fetch(m.port(), "POST", "/v1/chat/completions", Some(ask.to_string().as_bytes()), Duration::from_secs(240))
        .ok_or("it didn't answer")?;
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if code != 200 {
        return Err(v["error"]["message"].as_str().map(|e| e.chars().take(160).collect()).unwrap_or(format!("HTTP {code}")));
    }
    let speed = match m {
        Model::Own(Own::Llama(_)) => v["timings"]["predicted_per_second"].as_f64(),
        _ => strata::metrics(m.port()).and_then(|m| m.requests.first().and_then(|r| r.decode_tok_s)),
    };
    speed.filter(|s| s.is_finite() && *s > 0.0).ok_or("it didn't say how fast it was".into())
}

// ---- what must be put back ----------------------------------------------------------------------------------

/// A test under way: `what.json` in its folder says which model, next to copies of the files the test changes.
struct Kept {
    dir: PathBuf,
}

fn kept_dir(log_dir: &Path) -> PathBuf {
    log_dir.join("speed-test")
}

/// Strata's own files for a preset that hold its context.
fn strata_files(launch: &Path) -> Vec<PathBuf> {
    vec![launch.to_path_buf(), launch.with_extension("choices.json")]
}

impl Kept {
    fn keep(t: &Tools, m: &Model) -> Result<Kept, String> {
        let dir = kept_dir(&t.log_dir);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let what = match m {
            // ("llama", "basalt": its name)
            Model::Own(m) => json!({ m.engine().key(): m.name(), "port": m.port() }),
            Model::Strata { name, port, launch } => {
                for (i, f) in strata_files(launch).iter().enumerate().filter(|(_, f)| f.is_file()) {
                    std::fs::copy(f, dir.join(format!("{i}.copy"))).map_err(|e| format!("couldn't copy {}: {e}", f.display()))?;
                }
                json!({ "strata": name, "port": port, "launch": launch })
            }
        };
        // written last: without it there's nothing to put back
        std::fs::write(dir.join("what.json"), what.to_string()).map_err(|e| e.to_string())?;
        Ok(Kept { dir })
    }

    fn put_back(self) -> Result<(), String> {
        let what: Value = std::fs::read_to_string(self.dir.join("what.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
        if let Some(launch) = what["launch"].as_str() {
            for (i, f) in strata_files(Path::new(launch)).iter().enumerate() {
                let copy = self.dir.join(format!("{i}.copy"));
                if copy.is_file() {
                    std::fs::copy(&copy, f).map_err(|e| format!("couldn't put {} back: {e}", f.display()))?;
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        Ok(())
    }
}

/// The tray was closed during a test: stop the small-context server it left and put the files back.
pub fn recover(t: &Tools) {
    let dir = kept_dir(&t.log_dir);
    let Some(what) = std::fs::read_to_string(dir.join("what.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) else { return };
    crate::log("a speed test was cut short: putting things back");
    let port = what["port"].as_u64().unwrap_or(0) as u16;
    let own = [Engine::Llama, Engine::Basalt].into_iter().find_map(|e| Some((e, what[e.key()].as_str()?)));
    if let Some((e, name)) = own {
        let _ = engine::stop(e, name, port, &t.log_dir);
    } else if let (Some(name), true) = (what["strata"].as_str(), strata::health(port) != Server::Down) {
        let _ = strata::run(&t.strata, &["launch", "--stop", "--preset", name], &t.log_dir, "stop");
    }
    if let Err(e) = (Kept { dir }).put_back() {
        crate::log(&e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preset_keeps_its_context() {
        let dir = std::env::temp_dir().join(format!("qwktray speed {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let launch = dir.join("my.model.json");
        let choices = dir.join("my.model.choices.json");
        let before = |f: &Path, t: &str| std::fs::write(f, t).unwrap();
        before(&launch, "{\"a\":1}");
        before(&choices, "{\"context\":262144}");
        let t = Tools { strata: "none".into(), llama_dir: "none".into(), basalt_dir: "none".into(), think: Default::default(), log_dir: dir.join("logs") };
        let m = Model::Strata { name: "my.model".into(), port: 1, launch: launch.clone() };
        let kept = Kept::keep(&t, &m).unwrap();
        before(&choices, "{\"context\":8192}");
        before(&launch, "{\"a\":2}");
        kept.put_back().unwrap();
        assert_eq!(std::fs::read_to_string(&choices).unwrap(), "{\"context\":262144}");
        assert_eq!(std::fs::read_to_string(&launch).unwrap(), "{\"a\":1}");
        assert!(!kept_dir(&t.log_dir).exists());
        // cut short: the next start puts them back
        let _cut = Kept::keep(&t, &m).unwrap();
        before(&choices, "{\"context\":8192}");
        recover(&t);
        assert_eq!(std::fs::read_to_string(&choices).unwrap(), "{\"context\":262144}");
        recover(&t); // nothing left to do
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// On this PC, with a real Strata preset (QWK_PRESET): its files are the same after.
    #[test]
    #[ignore]
    fn live_strata_preset() {
        let Ok(name) = std::env::var("QWK_PRESET") else { return };
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
        let launch = local.join(format!(r"Strata\launch\{name}.json"));
        let read = || strata_files(&launch).iter().map(|f| std::fs::read(f).unwrap()).collect::<Vec<_>>();
        let before = read();
        let log_dir = std::env::temp_dir().join("qwktray speed live");
        std::fs::create_dir_all(&log_dir).unwrap();
        let t = Tools { strata: local.join(r"Strata\terminal\current\bin\strata.cmd"), llama_dir: "none".into(), basalt_dir: "none".into(), think: Default::default(), log_dir };
        let m = Model::Strata { name, port: 8080, launch: launch.clone() };
        let r = run(&t, &m, None);
        println!("speed: {r:?}; files as before: {}; server: {:?}", read() == before, m.health());
        assert!(r.is_ok() && read() == before && m.health() == Server::Down);
    }
}
