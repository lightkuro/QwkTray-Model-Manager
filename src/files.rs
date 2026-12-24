//! What the window needs to know about files (sizes, whether they're there, small JSON files), remembered.
//!
//! The panel is filled again every second or so. Asking the disk each time made the whole window stand still whenever the
//! disk was busy, which is just when a model loads. So the last answer is used at once, and an old one is asked for again
//! on another thread. Only the very first question about a file waits for the disk.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::packs::Pack;

/// Answers older than this are asked for again.
const OLD: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Stat {
    pub len: u64,
    pub modified: SystemTime,
    pub dir: bool,
}

struct Seen<T> {
    value: T,
    at: Instant,
    asking: bool,
}

type Known<T> = Mutex<Option<HashMap<PathBuf, Seen<T>>>>;

static STATS: Known<Option<Stat>> = Mutex::new(None);
static JSON: Known<Option<Arc<Value>>> = Mutex::new(None);
static PACKS: Known<Arc<Vec<Pack>>> = Mutex::new(None);

/// The thread that asks again.
fn worker() -> &'static Mutex<mpsc::Sender<Box<dyn FnOnce() + Send>>> {
    static W: OnceLock<Mutex<mpsc::Sender<Box<dyn FnOnce() + Send>>>> = OnceLock::new();
    W.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        std::thread::spawn(move || rx.into_iter().for_each(|f| f()));
        Mutex::new(tx)
    })
}

fn known<T: Clone + Send + 'static>(map: &'static Known<T>, path: &Path, old: Duration, ask: fn(&Path) -> T) -> T {
    let put = move |path: PathBuf, value: T| {
        map.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(path, Seen { value, at: Instant::now(), asking: false });
    };
    {
        let mut m = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = m.get_or_insert_with(HashMap::new).get_mut(path) {
            if s.at.elapsed() > old && !s.asking {
                s.asking = true;
                let p = path.to_path_buf();
                let _ = worker().lock().unwrap_or_else(|e| e.into_inner()).send(Box::new(move || {
                    let v = ask(&p);
                    put(p, v);
                }));
            }
            return s.value.clone();
        }
    }
    let v = ask(path); // never while holding the map
    put(path.to_path_buf(), v.clone());
    v
}

fn ask_stat(p: &Path) -> Option<Stat> {
    let m = std::fs::metadata(p).ok()?;
    Some(Stat { len: m.len(), modified: m.modified().ok()?, dir: m.is_dir() })
}

fn ask_json(p: &Path) -> Option<Arc<Value>> {
    serde_json::from_str(std::fs::read_to_string(p).ok()?.trim_start_matches('\u{feff}')).ok().map(Arc::new)
}

pub fn stat(p: &Path) -> Option<Stat> {
    if cfg!(test) { ask_stat(p) } else { known(&STATS, p, OLD, ask_stat) }
}
pub fn len(p: &Path) -> Option<u64> {
    stat(p).map(|s| s.len)
}
pub fn exists(p: &Path) -> bool {
    stat(p).is_some()
}
pub fn is_file(p: &Path) -> bool {
    stat(p).is_some_and(|s| !s.dir)
}
pub fn is_dir(p: &Path) -> bool {
    stat(p).is_some_and(|s| s.dir)
}
pub fn json(p: &Path) -> Option<Arc<Value>> {
    if cfg!(test) { ask_json(p) } else { known(&JSON, p, OLD, ask_json) }
}
pub fn packs(dir: &Path) -> Arc<Vec<Pack>> {
    if cfg!(test) { Arc::new(crate::packs::load(dir)) } else { known(&PACKS, dir, OLD, |d| Arc::new(crate::packs::load(d))) }
}

/// The user just changed something on disk through the tray: the next question goes to the disk.
pub fn forget() {
    *STATS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *JSON.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *PACKS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_answer_is_used_while_the_disk_is_slow() {
        static M: Known<u64> = Mutex::new(None);
        fn slow(_: &Path) -> u64 {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            std::thread::sleep(Duration::from_millis(150));
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
        }
        let (p, old) = (Path::new("x"), Duration::from_millis(30));
        assert_eq!(known(&M, p, old, slow), 1, "the first one waits");
        std::thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        assert_eq!((known(&M, p, old, slow), known(&M, p, old, slow)), (1, 1));
        assert!(t.elapsed() < Duration::from_millis(100), "an old answer, at once");
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(known(&M, p, Duration::from_secs(9), slow), 2, "and then the new one, asked for once");
    }
}
