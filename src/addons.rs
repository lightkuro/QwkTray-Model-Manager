//! Add-ons: programs of the user's own that run beside the tray, each in a folder of its own under `addons`, next to the
//! tray's settings, described by an `addon.json`. Updates leave that folder alone. See docs/addons.md.
//!
//! An add-on works through the gateway, like any app. On top of that it can have switches in Settings › Extensions and
//! say which pages it has, one line of JSON at a time over its output; the tray answers over its input.
//!
//! Off until turned on, after seeing what it runs. A fingerprint of its folder is taken then: if a file in it changes,
//! it's off again. It runs as the user, like any program they start: only add ones you trust.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::gateway;

const MAX_ADDONS: usize = 20;
const MAX_FILES: usize = 2000;
const MAX_FOLDER: u64 = 512 << 20;
const MAX_LINE: u64 = 256 << 10;
const TRIES: u32 = 3;
/// What an add-on that's turned off gets to put things back in order.
const LAST_WORDS: Duration = Duration::from_secs(8);

/// What the user allowed when turning one on.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Grant {
    pub on: bool,
    /// the fingerprint of its folder then
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Addon {
    /// its folder's name
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    /// the program (a file in the folder, or a name found on PATH) and its arguments
    pub run: Vec<String>,
    pub dir: PathBuf,
    /// what's wrong with it (it can't be turned on)
    pub error: Option<String>,
}

impl Addon {
    pub fn title(&self) -> String {
        format!("{} {}", self.name, self.version).trim().to_string()
    }

    pub fn run_line(&self) -> String {
        self.run.iter().map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a.clone() }).collect::<Vec<_>>().join(" ")
    }
}

/// A switch an add-on has in the settings.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Row {
    pub key: String,
    pub title: String,
    pub text: String,
    pub on: bool,
    /// a page to open ("": none)
    pub link: String,
}

pub fn dir(settings: &Path) -> PathBuf {
    crate::config::beside(settings, "addons")
}

/// Every folder with an `addon.json`, by name. Broken ones are listed with what's wrong.
pub fn load(root: &Path) -> Vec<Addon> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.join("addon.json").is_file()).collect();
    dirs.sort();
    dirs.truncate(MAX_ADDONS);
    dirs.iter().map(|d| parse(d)).collect()
}

fn parse(d: &Path) -> Addon {
    let id = d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut a = Addon { id: id.clone(), name: id.clone(), description: String::new(), version: String::new(), run: vec![], dir: d.to_path_buf(), error: None };
    let v: Value = match std::fs::read_to_string(d.join("addon.json")).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())) {
        Ok(v) => v,
        Err(e) => {
            a.error = Some(format!("addon.json can't be read: {e}"));
            return a;
        }
    };
    let text = |k: &str, max: usize| v[k].as_str().unwrap_or("").trim().chars().take(max).collect::<String>();
    a.name = Some(text("name", 40)).filter(|n| !n.is_empty()).unwrap_or(id);
    a.description = text("description", 300);
    a.version = text("version", 20);
    a.run = match &v["run"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(l) => l.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        _ => vec![],
    };
    let prog = a.run.first().map(|p| p.trim().to_string()).unwrap_or_default();
    a.error = if a.id.contains(':') || prog.is_empty() {
        Some("addon.json doesn't say what to run (\"run\").".into())
    } else if prog.contains("..") || Path::new(&prog).is_absolute() {
        Some("\"run\" must name a file in the add-on's folder, or a program such as python.".into())
    } else if prog.contains(['/', '\\']) && !d.join(&prog).is_file() {
        Some(format!("{prog} isn't in the add-on's folder."))
    } else {
        None
    };
    a
}

/// A fingerprint of every file in the folder, names and contents.
pub fn fingerprint(dir: &Path) -> Result<String, String> {
    let (mut files, mut stack) = (vec![], vec![dir.to_path_buf()]);
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).map_err(|e| e.to_string())?.flatten() {
            if e.file_type().map_err(|e| e.to_string())?.is_dir() { stack.push(e.path()) } else { files.push(e.path()) }
            if files.len() > MAX_FILES {
                return Err(format!("it has over {MAX_FILES} files"));
            }
        }
    }
    files.sort();
    let mut h = crate::net::Sha256::new();
    let (mut total, mut buf) = (0u64, vec![0u8; 256 << 10]);
    for f in files {
        let rel = f.strip_prefix(dir).unwrap_or(&f).to_string_lossy().replace('\\', "/");
        let mut file = std::fs::File::open(&f).map_err(|e| format!("{rel}: {e}"))?;
        let size = file.metadata().map_err(|e| format!("{rel}: {e}"))?.len();
        total += size;
        if total > MAX_FOLDER {
            return Err(format!("its folder is over {} MB", MAX_FOLDER >> 20));
        }
        // (the lengths too, so that nothing can move from one file or name into the next)
        h.add(&(rel.len() as u64).to_le_bytes());
        h.add(rel.as_bytes());
        h.add(&size.to_le_bytes());
        loop {
            let n = file.read(&mut buf).map_err(|e| format!("{rel}: {e}"))?;
            if n == 0 {
                break;
            }
            h.add(&buf[..n]);
        }
    }
    Ok(h.hex())
}

// ---- running them ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct State {
    /// what should run, each with the fingerprint it was approved with
    want: Vec<(Addon, String)>,
    live: BTreeMap<String, Live>,
    /// turned off because their files changed: (id, name), until the settings know
    changed: Vec<(String, String)>,
    /// where QwkTray's settings are
    home: PathBuf,
    /// counts the programs started, so a late word of an earlier one isn't taken for the present one's
    count: u64,
    /// the thread that looks after them is there
    kept: bool,
    ended: bool,
}

struct Live {
    n: u64,
    hash: String,
    tries: u32,
    stage: Stage,
    rows: Vec<Row>,
    pages: Vec<Value>,
}

enum Stage {
    Starting,
    Runs { child: Child, input: ChildStdin, _job: Option<Job>, port: u16 },
    /// why, and when it's tried again
    Failed(String, Instant),
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    f(state().get_or_insert_with(State::default))
}

/// What should run now (called when the settings changed, and at the start).
pub fn want(settings: &Path, list: Vec<(Addon, String)>) {
    let start = with(|s| {
        s.home = settings.parent().map(Path::to_path_buf).unwrap_or_default();
        for (a, _) in &list {
            // a failed one that's turned on again gets another chance
            if !s.want.iter().any(|(w, _)| w.id == a.id) && s.live.get(&a.id).is_some_and(|l| matches!(l.stage, Stage::Failed(..))) {
                s.live.remove(&a.id);
            }
        }
        s.want = list;
        !s.want.is_empty() && !std::mem::replace(&mut s.kept, true)
    });
    if start {
        std::thread::spawn(|| {
            while !with(|s| s.ended) {
                keep();
                std::thread::sleep(Duration::from_millis(700));
            }
        });
    }
}

fn gateway_port() -> u16 {
    gateway::hub().filter(|h| h.is_open()).map(|h| h.port()).unwrap_or(0)
}

/// Start what's missing, stop what shouldn't run, and tell them where the gateway is.
fn keep() {
    let port = gateway_port();
    let (gone, start) = with(|s| {
        let State { want, live, .. } = s;
        let ids: Vec<String> = live.iter().filter(|(id, l)| !want.iter().any(|(a, h)| a.id == **id && l.hash == *h)).map(|(id, _)| id.clone()).collect();
        let gone: Vec<Live> = ids.iter().filter_map(|id| live.remove(id)).collect();
        for l in live.values_mut() {
            let Stage::Runs { child, input, port: told, .. } = &mut l.stage else { continue };
            if let Ok(Some(code)) = child.try_wait() {
                l.stage = Stage::Failed(format!("it stopped (exit code {})", code.code().unwrap_or(-1)), Instant::now() + Duration::from_secs(5));
                (l.rows, l.pages) = (vec![], vec![]);
            } else if *told != port {
                *told = port;
                let _ = say(input, &json!({ "gateway": port }));
            }
        }
        let mut start = vec![];
        for (a, hash) in want.clone() {
            let tries = match live.get(&a.id) {
                None => 0,
                Some(Live { stage: Stage::Failed(_, at), tries, .. }) if *tries < TRIES && Instant::now() > *at => *tries,
                _ => continue,
            };
            s.count += 1;
            live.insert(a.id.clone(), Live { n: s.count, hash: hash.clone(), tries: tries + 1, stage: Stage::Starting, rows: vec![], pages: vec![] });
            start.push((s.count, a, hash, s.home.clone()));
        }
        (gone, start)
    });
    for l in gone {
        std::thread::spawn(move || leave(l));
    }
    for (n, a, hash, home) in start {
        std::thread::spawn(move || open(n, a, hash, home, port));
    }
}

fn say(input: &mut ChildStdin, v: &Value) -> std::io::Result<()> {
    input.write_all(format!("{v}\n").as_bytes()).and_then(|_| input.flush())
}

/// It was turned off: it may put things back in order (what it shared, for one), then it ends.
fn leave(l: Live) {
    let Stage::Runs { mut child, mut input, _job, .. } = l.stage else { return };
    let _ = say(&mut input, &json!({ "off": true }));
    drop(input);
    let until = Instant::now() + LAST_WORDS;
    while Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    // (what it started ends with the job)
}

fn open(n: u64, a: Addon, hash: String, home: PathBuf, port: u16) {
    let failed = |why: String| {
        crate::log(&format!("add-on {}: {why}", a.id));
        with(|s| {
            if let Some(l) = s.live.get_mut(&a.id).filter(|l| l.n == n) {
                l.stage = Stage::Failed(why, Instant::now() + Duration::from_secs(10));
            }
        });
    };
    match fingerprint(&a.dir) {
        Ok(h) if h == hash => {}
        Ok(_) => {
            crate::log(&format!("add-on {}: its files changed, so it's off", a.id));
            return with(|s| {
                s.want.retain(|(w, _)| w.id != a.id);
                s.live.remove(&a.id);
                s.changed.push((a.id.clone(), a.name.clone()));
            });
        }
        Err(e) => return failed(format!("its folder couldn't be checked ({e})")),
    }
    // (its own things don't go in its folder: that would change the fingerprint)
    let data = home.join("addons-data").join(&a.id);
    let _ = std::fs::create_dir_all(&data);
    let (mut child, job) = match spawn(&a, &home, &data) {
        Ok(c) => c,
        Err(e) => return failed(format!("couldn't start {} ({e})", a.run[0])),
    };
    let (Some(mut input), Some(out)) = (child.stdin.take(), child.stdout.take()) else { return };
    let _ = say(&mut input, &json!({ "gateway": port }));
    crate::log(&format!("add-on {} started (pid {})", a.id, child.id()));
    let left = with(|s| match s.live.get_mut(&a.id).filter(|l| l.n == n) {
        Some(l) => {
            l.stage = Stage::Runs { child, input, _job: job, port };
            None
        }
        None => Some(Live { n, hash, tries: 0, stage: Stage::Runs { child, input, _job: job, port }, rows: vec![], pages: vec![] }),
    });
    if let Some(l) = left {
        return leave(l); // turned off meanwhile
    }
    let mut r = BufReader::new(out);
    let mut line = vec![];
    loop {
        line.clear();
        match (&mut r).take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(k) if k > 0 && (k as u64) < MAX_LINE => {}
            _ => break,
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
        with(|s| {
            let Some(l) = s.live.get_mut(&a.id).filter(|l| l.n == n) else { return };
            l.tries = 0;
            if let Some(r) = v["rows"].as_array() {
                l.rows = r.iter().take(12).filter_map(|r| serde_json::from_value::<Row>(r.clone()).ok()).filter(|r| !r.key.is_empty() && !r.title.is_empty()).map(|r| Row { link: web(&r.link), ..r }).collect();
            }
            if let Some(p) = v["pages"].as_array() {
                l.pages = p.iter().take(12).filter_map(page).collect();
            }
        });
    }
}

fn spawn(a: &Addon, home: &Path, data: &Path) -> std::io::Result<(Child, Option<Job>)> {
    use crate::win::CommandExt;
    const NO_WINDOW: u32 = 0x0800_0000;
    let local = a.dir.join(&a.run[0]);
    let mut c = Command::new(if local.is_file() { local } else { PathBuf::from(&a.run[0]) });
    c.args(&a.run[1..]).current_dir(&a.dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    c.env("QWKTRAY_DIR", home).env("QWKTRAY_ADDON_DATA", data).creation_flags(NO_WINDOW);
    #[cfg(unix)]
    crate::linux::proc::dies_with_us(&mut c);
    let child = c.spawn()?;
    let job = Job::of(&child);
    Ok((child, job))
}

/// Only plain web addresses: they're opened in the browser.
fn web(u: &str) -> String {
    let fine = (u.starts_with("http://") || u.starts_with("https://")) && u.len() < 500 && !u.contains(|c: char| c.is_whitespace() || c.is_control() || "\"'<>".contains(c));
    if fine { u.to_string() } else { String::new() }
}

fn page(p: &Value) -> Option<Value> {
    let text = |k: &str| Some(p[k].as_str()?.trim().chars().take(60).collect::<String>()).filter(|t| !t.is_empty());
    let link = |k: &str| Some(web(p[k].as_str().unwrap_or(""))).filter(|u| !u.is_empty());
    Some(json!({ "id": text("id")?, "name": text("name")?, "running": p["running"] == true, "local": link("local")?, "url": link("url") }))
}

/// Ends with everything in it when it's let go.
#[cfg(unix)]
struct Job(crate::linux::proc::Group);

#[cfg(unix)]
impl Job {
    fn of(child: &Child) -> Option<Job> {
        crate::linux::proc::Group::of(child).map(Job)
    }
}

#[cfg(unix)]
impl Drop for Job {
    fn drop(&mut self) {
        self.0.end();
    }
}

#[cfg(windows)]
/// Ends with everything in it when it's let go, also when the tray itself ends any other way.
struct Job(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
// SAFETY: a job handle may be used and closed from any thread.
unsafe impl Send for Job {}

#[cfg(windows)]
impl Job {
    fn of(child: &Child) -> Option<Job> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::*;
        unsafe {
            let j = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if j.is_null() {
                return None;
            }
            let job = Job(j);
            let mut i: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            i.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(j, JobObjectExtendedLimitInformation, &i as *const _ as *const _, std::mem::size_of_val(&i) as u32) != 0;
            (set && AssignProcessToJobObject(j, child.as_raw_handle() as _) != 0).then_some(job)
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

// ---- for the tray ---------------------------------------------------------------------------------------------

/// How one is doing ("" when there's nothing to say), and its switches.
pub fn look(id: &str) -> (String, Vec<Row>) {
    with(|s| match s.live.get(id) {
        Some(Live { stage: Stage::Failed(why, _), .. }) => (format!("It isn't running: {why}"), vec![]),
        Some(Live { stage: Stage::Starting, .. }) => ("Starting…".into(), vec![]),
        Some(l) => (String::new(), l.rows.clone()),
        None => (String::new(), vec![]),
    })
}

/// The pages they all have, for `GET /x/pages`.
pub fn pages() -> Vec<Value> {
    with(|s| s.live.values().filter(|l| matches!(l.stage, Stage::Runs { .. })).flat_map(|l| l.pages.clone()).collect())
}

/// One of its switches was used. It answers with its rows as they are then.
pub fn toggle(id: &str, key: &str, on: bool) {
    with(|s| {
        if let Some(Live { stage: Stage::Runs { input, .. }, rows, .. }) = s.live.get_mut(id) {
            let _ = say(input, &json!({ "toggle": { "key": key, "on": on } }));
            if let Some(r) = rows.iter_mut().find(|r| r.key == key) {
                r.on = on;
            }
        }
    });
}

/// Those that were turned off because their files changed (told once).
pub fn changed() -> Vec<(String, String)> {
    with(|s| std::mem::take(&mut s.changed))
}

/// The tray quits: they end with it.
pub fn end() {
    let live = with(|s| {
        s.ended = true;
        std::mem::take(&mut s.live)
    });
    let mut left = vec![];
    for l in live.into_values() {
        if let Stage::Runs { child, input, _job, .. } = l.stage {
            drop(input); // (nothing more to come: time to go)
            left.push((child, _job));
        }
    }
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until && left.iter_mut().any(|(c, _)| matches!(c.try_wait(), Ok(None))) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("qwktray-addons-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn addons_are_read_and_followed() {
        let root = tmp("read");
        for (id, text) in [("good", r#"{"name":"Good","version":"1.0","run":["python","-I","a b.py"]}"#), ("up", r#"{"run":"..\\x.exe"}"#), ("abs", r#"{"run":"C:\\x.exe"}"#), ("none", "{}"), ("not", "nope"), ("sub", r#"{"run":"bin/x.exe"}"#)] {
            std::fs::create_dir_all(root.join(id)).unwrap();
            std::fs::write(root.join(id).join("addon.json"), text).unwrap();
        }
        std::fs::create_dir_all(root.join("something else")).unwrap();
        let l = load(&root);
        assert_eq!(l.iter().filter(|a| a.error.is_none()).map(|a| a.id.as_str()).collect::<Vec<_>>(), ["good"]);
        assert_eq!(l.len(), 6);
        let g = l.iter().find(|a| a.id == "good").unwrap();
        assert_eq!((g.title().as_str(), g.run_line().as_str()), ("Good 1.0", "python -I \"a b.py\""));
        let a = fingerprint(&g.dir).unwrap();
        assert_eq!(a, fingerprint(&g.dir).unwrap());
        std::fs::write(g.dir.join("a b.py"), "x").unwrap();
        let b = fingerprint(&g.dir).unwrap();
        std::fs::rename(g.dir.join("a b.py"), g.dir.join("a c.py")).unwrap();
        assert!(a != b && b != fingerprint(&g.dir).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_plain_addresses_become_pages() {
        assert_eq!(page(&json!({ "id": "a", "name": "A", "local": "http://127.0.0.1:7871", "url": "javascript:x" })).unwrap(), json!({ "id": "a", "name": "A", "running": false, "local": "http://127.0.0.1:7871", "url": null }));
        assert!(page(&json!({ "id": "a", "name": "A", "local": "file:///c:/x" })).is_none() && page(&json!({ "name": "A", "local": "http://x" })).is_none());
        assert_eq!((web("http://a b"), web("https://a/\"x")), (String::new(), String::new()));
    }

    /// A whole life: started, it speaks, a switch is used, it's turned off and gets its last word, and it's off when its
    /// files change.
    #[test]
    fn one_runs_and_ends() {
        let root = tmp("run");
        let d = root.join("addons").join("ps");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("addon.json"), if cfg!(windows) { r#"{"name":"Ps","run":["powershell","-NoProfile","-ExecutionPolicy","Bypass","-File","a.ps1"]}"# } else { r#"{"name":"Ps","run":["sh","a.sh"]}"# }).unwrap();
        std::fs::write(d.join("a.sh"), r#"
echo '{"rows":[{"key":"k","title":"T","link":"http://127.0.0.1:1"},{"title":"no key"}],"pages":[{"id":"p","name":"P","local":"http://127.0.0.1:1"}]}'
while read -r l; do
  printf '%s\n' "$l" >> "$QWKTRAY_ADDON_DATA/log.txt"
  case "$l" in *toggle*) echo '{"rows":[{"key":"k","title":"T2","on":true}]}' ;; esac
done
"#).unwrap();
        std::fs::write(d.join("a.ps1"), r#"
$log = Join-Path $env:QWKTRAY_ADDON_DATA 'log.txt'
[Console]::Out.WriteLine('{"rows":[{"key":"k","title":"T","link":"http://127.0.0.1:1"},{"title":"no key"}],"pages":[{"id":"p","name":"P","local":"http://127.0.0.1:1"}]}')
while ($null -ne ($l = [Console]::In.ReadLine())) {
  Add-Content $log $l
  if ($l -like '*toggle*') { [Console]::Out.WriteLine('{"rows":[{"key":"k","title":"T2","on":true}]}') }
}
"#).unwrap();
        let settings = root.join("tray-settings.json");
        let a = load(&dir(&settings)).remove(0);
        let hash = fingerprint(&a.dir).unwrap();
        let until = |what: &str, f: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !f() {
                assert!(Instant::now() < end, "{what}: {:?}", look("ps"));
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        want(&settings, vec![(a.clone(), hash.clone())]);
        until("it says what it has", &|| look("ps").1.len() == 1 && pages().len() == 1);
        toggle("ps", "k", true);
        until("it answers a switch", &|| look("ps").1.first().is_some_and(|r| r.title == "T2" && r.on));
        want(&settings, vec![]);
        until("it's gone", &|| look("ps").1.is_empty() && pages().is_empty());
        let log = root.join("addons-data").join("ps").join("log.txt");
        until("its last word", &|| std::fs::read_to_string(&log).unwrap_or_default().contains("\"off\":true"));
        let said = std::fs::read_to_string(&log).unwrap();
        assert!(said.contains("{\"gateway\":0}") && said.contains("\"toggle\":{\"key\":\"k\",\"on\":true}"), "{said}");
        std::fs::write(d.join("new.txt"), "x").unwrap();
        want(&settings, vec![(a, hash)]);
        until("changed files turn it off", &|| changed() == [("ps".to_string(), "Ps".to_string())]);
        assert!(look("ps").1.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The image pages' add-on with a gateway of its own and a stand-in for ComfyUI:
    /// `QWK_ADDON=…\image-pages (a folder with addon.json) cargo test the_image_pages_addon -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn the_image_pages_addon() {
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;
        let from = PathBuf::from(std::env::var_os("QWK_ADDON").expect("QWK_ADDON"));
        let root = tmp("pages");
        let d = root.join("addons").join("image-pages");
        std::fs::create_dir_all(&d).unwrap();
        for f in std::fs::read_dir(&from).unwrap().flatten().filter(|f| f.path().is_file()) {
            std::fs::copy(f.path(), d.join(f.file_name())).unwrap();
        }
        // the app: answers everything, slowly when it draws, and keeps what it was asked
        let app = TcpListener::bind("127.0.0.1:0").unwrap();
        let app_port = app.local_addr().unwrap().port();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = asked.clone();
        std::thread::spawn(move || {
            for c in app.incoming().flatten() {
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(c);
                    let mut head = String::new();
                    while r.read_line(&mut head).is_ok_and(|n| n > 2) {}
                    let line = head.lines().next().unwrap_or("").to_string();
                    if line.starts_with("POST /prompt") {
                        std::thread::sleep(Duration::from_millis(1500));
                    }
                    log.lock().unwrap().push(head);
                    let _ = r.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"app\":\"yes\"}");
                });
            }
        });
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut s = crate::config::Settings { gateway_port: port, ..Default::default() };
        s.extensions = Some([("gateway", true), ("services", true)].map(|(k, v)| (k.to_string(), v)).into());
        s.services = vec![crate::config::Service { id: "comfyui".into(), label: "ComfyUI".into(), kind: "image".into(), backend: "comfy".into(), external: true, port: app_port, ..Default::default() }];
        // (as if it had been part of the tray before: the same door stays)
        let door = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        std::fs::write(root.join("private-modules.json"), format!("{{\"ports\":{{\"comfyui\":{door}}},\"shared\":[],\"served\":[]}}")).unwrap();
        gateway::start(s, root.join("logs"), |_| {});
        let http = |port: u16, head: &str| {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            c.write_all(format!("{head}\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n").as_bytes()).unwrap();
            let mut out = String::new();
            let _ = c.read_to_string(&mut out);
            out
        };
        let until = |what: &str, f: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !f() {
                assert!(Instant::now() < end, "{what}: {:?} {:?}", look("image-pages"), pages());
                std::thread::sleep(Duration::from_millis(50));
            }
            println!("ok   {what}");
        };
        let settings = root.join("tray-settings.json");
        let a = load(&dir(&settings)).remove(0);
        assert_eq!(a.error, None);
        let hash = fingerprint(&a.dir).unwrap();
        println!("apps: {}", http(port, "GET /x/apps HTTP/1.1").lines().last().unwrap());
        want(&settings, vec![(a, hash)]);
        until("its switch and page are there", &|| look("image-pages").1.len() == 1 && pages().len() == 1);
        println!("{:?}\n{}", look("image-pages").1[0], http(port, "GET /x/pages HTTP/1.1").lines().last().unwrap());
        assert_eq!(pages()[0]["local"], format!("http://127.0.0.1:{door}"), "the address from before");
        assert!(http(door, "GET /hello HTTP/1.1").ends_with("{\"app\":\"yes\"}"));
        assert!(asked.lock().unwrap().iter().any(|h| h.starts_with("GET /hello") && h.contains(&format!("Host: 127.0.0.1:{app_port}"))));
        assert!(http(door, "GET / HTTP/1.1\r\nOrigin: https://evil.com").starts_with("HTTP/1.1 403"));
        // drawing takes the app's turn on the card, and gives it back
        let hub = gateway::hub().unwrap();
        let using = || hub.usage("comfyui").inflight;
        assert_eq!(using(), 0);
        let t = std::thread::spawn(move || {
            let mut c = TcpStream::connect(("127.0.0.1", door)).unwrap();
            c.write_all(b"POST /prompt HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}").unwrap();
            let mut out = String::new();
            let _ = c.read_to_string(&mut out);
            out
        });
        until("it has its turn while it draws", &|| using() == 1);
        assert!(t.join().unwrap().ends_with("{\"app\":\"yes\"}"));
        until("and gives it back", &|| using() == 0);
        // keep offline, and back
        hub.stop_everything();
        until("offline, the door is shut", &|| TcpStream::connect_timeout(&([127, 0, 0, 1], door).into(), Duration::from_millis(200)).is_err() && pages().is_empty());
        want(&settings, vec![]);
        until("turned off, it ends", &|| look("image-pages").1.is_empty());
        end();
        let _ = std::fs::remove_dir_all(&root);
    }
}
