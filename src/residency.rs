//! What may be on the GPU at once. Text, voice and image models share one card: each has a memory estimate, a
//! policy and a "large" mark, and before a model loads, `plan` says which loaded ones must unload first.
//!
//! - auto: loads on request; unloads when idle, or when another model needs the room.
//! - keep: stays loaded; only a large model (or the user) unloads it, and it comes back after.
//! - manual: requests never load it.
//!
//! One text model can be the default ("keep" on a text model): other models push it out like any other, and it comes
//! back once none of them was used for a while (`default_back`).
//!
//! A large model gets the machine to itself: loading it unloads every other model, kept ones included.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy {
    Auto,
    Keep,
    Manual,
}

impl Policy {
    pub fn parse(s: Option<&str>) -> Policy {
        match s {
            Some("keep") => Policy::Keep,
            Some("manual") => Policy::Manual,
            _ => Policy::Auto,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Policy::Auto => "auto",
            Policy::Keep => "keep",
            Policy::Manual => "manual",
        }
    }
}

/// One model as the planner sees it.
#[derive(Clone, Debug)]
pub struct Unit {
    pub id: String,
    pub vram: f64,
    pub ram: f64,
    pub large: bool,
    pub policy: Policy,
    pub loaded: bool,
    pub last_used: Instant,
    /// runs on the CPU: never in the way of another model, and nothing is in its way
    pub cpu: bool,
}

/// The room there is: VRAM for models (the card minus a reserve) and RAM free right now (minus a reserve).
#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub vram: f64,
    pub ram_free: f64,
}

/// Which loaded models must unload (in this order) before `want` loads; Err says why it can't load now.
pub fn plan(units: &[Unit], want: &str, room: Room, by_request: bool) -> Result<Vec<String>, String> {
    let Some(w) = units.iter().find(|u| u.id == want) else { return Err(format!("no model called {want}")) };
    if w.loaded {
        return Ok(vec![]);
    }
    if by_request && w.policy == Policy::Manual {
        return Err(format!("{want} is set to load only from the tray"));
    }
    if w.cpu {
        return Ok(vec![]);
    }
    let others: Vec<&Unit> = units.iter().filter(|u| u.loaded && !u.cpu && u.id != want).collect();
    if w.large {
        // the whole machine: everything else goes, kept models too (they come back once it unloads)
        let mut v: Vec<&Unit> = others;
        v.sort_by_key(|u| u.last_used);
        return Ok(v.into_iter().map(|u| u.id.clone()).collect());
    }
    let mut out: Vec<String> = vec![];
    // a large model is loaded: a small one can only come in if it may go
    for l in others.iter().filter(|u| u.large) {
        if l.policy == Policy::Keep {
            return Err(format!("{} is kept loaded and needs the whole GPU", l.id));
        }
        out.push(l.id.clone());
    }
    let mut rest: Vec<&Unit> = others.into_iter().filter(|u| !u.large).collect();
    rest.sort_by_key(|u| u.last_used); // least recently used first
    let fits = |rest: &[&Unit], out: &[String]| {
        let kept: Vec<&&Unit> = rest.iter().filter(|u| !out.contains(&u.id)).collect();
        let vram: f64 = kept.iter().map(|u| u.vram).sum();
        let freed: f64 = units.iter().filter(|u| out.contains(&u.id)).map(|u| u.ram).sum();
        vram + w.vram <= room.vram && w.ram <= room.ram_free + freed
    };
    for u in rest.iter() {
        if fits(&rest, &out) {
            return Ok(out);
        }
        if u.policy != Policy::Keep {
            out.push(u.id.clone());
        }
    }
    if fits(&rest, &out) {
        Ok(out)
    } else if w.vram > room.vram {
        Err(format!("{want} needs about {:.0} GB of VRAM; the card has {:.0} GB for models", w.vram, room.vram))
    } else {
        Err(format!("{want} doesn't fit beside the models kept loaded"))
    }
}

/// Kept models that are unloaded and could come back now (no large model loaded, and they fit).
pub fn to_restore(units: &[Unit], room: Room) -> Vec<String> {
    if units.iter().any(|u| u.loaded && u.large) {
        return vec![];
    }
    let mut vram: f64 = units.iter().filter(|u| u.loaded).map(|u| u.vram).sum();
    let mut ram = room.ram_free;
    let mut out = vec![];
    for u in units.iter().filter(|u| u.policy == Policy::Keep && !u.loaded && !u.large) {
        if vram + u.vram <= room.vram && u.ram <= ram {
            vram += u.vram;
            ram -= u.ram;
            out.push(u.id.clone());
        }
    }
    out
}

/// The default text model is out: may it come back now, and which loaded models go for it? Only once no other model on
/// the GPU was used for `after`. `used`: how long ago a model was used last (None: not since the tray started).
pub fn default_back(units: &[Unit], id: &str, room: Room, after: Duration, used: &dyn Fn(&str) -> Option<Duration>) -> Option<Vec<String>> {
    if units.iter().any(|u| u.id == id && u.loaded) || units.iter().any(|u| !u.cpu && u.id != id && used(&u.id).is_some_and(|t| t < after)) {
        return None;
    }
    // a voice kept loaded makes room too: it had its time, and it comes back with its next request
    let all: Vec<Unit> = units.iter().map(|u| Unit { policy: if u.policy == Policy::Keep { Policy::Auto } else { u.policy }, ..u.clone() }).collect();
    plan(&all, id, room, false).ok()
}

/// Loaded models that a large loaded model says must go (it got loaded some other way, e.g. a request straight to Strata).
pub fn crowding(units: &[Unit]) -> Vec<String> {
    // of two large ones, the one used last stays
    match units.iter().filter(|u| u.loaded && u.large && !u.cpu).max_by_key(|u| u.last_used) {
        Some(l) => units.iter().filter(|u| u.loaded && !u.cpu && u.id != l.id).map(|u| u.id.clone()).collect(),
        None => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(id: &str, vram: f64, large: bool, policy: Policy, loaded: bool, age: u64) -> Unit {
        Unit { id: id.into(), vram, ram: 1.0, large, policy, loaded, last_used: Instant::now() - Duration::from_secs(age), cpu: false }
    }
    const ROOM: Room = Room { vram: 11.0, ram_free: 20.0 };

    #[test]
    fn small_models_share_the_card() {
        let units = [u("nemotron", 6.0, false, Policy::Auto, true, 5), u("breeze", 4.5, false, Policy::Auto, false, 0)];
        assert_eq!(plan(&units, "breeze", ROOM, true), Ok(vec![]));
    }

    #[test]
    fn a_large_model_clears_everything_kept_ones_too() {
        let units = [
            u("nemotron", 6.0, false, Policy::Auto, true, 50),
            u("breeze", 4.5, false, Policy::Keep, true, 10),
            u("drama-3", 10.5, true, Policy::Auto, false, 0),
        ];
        assert_eq!(plan(&units, "drama-3", ROOM, true), Ok(vec!["nemotron".to_string(), "breeze".to_string()]));
    }

    #[test]
    fn a_small_model_evicts_a_large_auto_one_but_not_a_kept_one() {
        let mut units = vec![u("qwen", 11.0, true, Policy::Auto, true, 5), u("breeze", 4.5, false, Policy::Auto, false, 0)];
        assert_eq!(plan(&units, "breeze", ROOM, true), Ok(vec!["qwen".to_string()]));
        units[0].policy = Policy::Keep;
        assert!(plan(&units, "breeze", ROOM, true).is_err());
    }

    #[test]
    fn evicts_least_recently_used_auto_models_until_it_fits_and_never_kept_ones() {
        let units = [
            u("a", 4.0, false, Policy::Keep, true, 100),
            u("b", 3.0, false, Policy::Auto, true, 90),
            u("c", 3.0, false, Policy::Auto, true, 10),
            u("new", 4.0, false, Policy::Auto, false, 0),
        ];
        // 10 loaded + 4 > 11: b (oldest auto) goes; a is kept even though it's older
        assert_eq!(plan(&units, "new", ROOM, true), Ok(vec!["b".to_string()]));
    }

    #[test]
    fn manual_models_never_load_from_a_request() {
        let units = [u("drama-3", 10.5, true, Policy::Manual, false, 0)];
        assert!(plan(&units, "drama-3", ROOM, true).is_err());
        assert_eq!(plan(&units, "drama-3", ROOM, false), Ok(vec![]));
    }

    #[test]
    fn kept_models_come_back_once_the_large_one_is_gone() {
        let mut units = vec![u("qwen", 11.0, true, Policy::Auto, true, 0), u("breeze", 4.5, false, Policy::Keep, false, 0)];
        assert!(to_restore(&units, ROOM).is_empty());
        assert_eq!(crowding(&units), Vec::<String>::new());
        units[0].loaded = false;
        assert_eq!(to_restore(&units, ROOM), vec!["breeze".to_string()]);
        units[1].loaded = true;
        units[0].loaded = true;
        assert_eq!(crowding(&units), vec!["breeze".to_string()]);
    }

    #[test]
    fn the_default_comes_back_once_the_others_are_quiet() {
        let after = Duration::from_secs(300);
        let mut units = vec![u("def", 7.0, false, Policy::Auto, false, 0), u("big", 11.0, true, Policy::Auto, true, 0), u("voice", 4.5, false, Policy::Keep, false, 0)];
        let ago = |big: Option<u64>, voice: Option<u64>| move |id: &str| match id { "big" => big, "voice" => voice, _ => Some(1) }.map(Duration::from_secs);
        assert_eq!(default_back(&units, "def", ROOM, after, &ago(Some(100), None)), None, "in use a moment ago");
        assert_eq!(default_back(&units, "def", ROOM, after, &ago(Some(301), None)), Some(vec!["big".to_string()]));
        assert_eq!(default_back(&units, "def", ROOM, after, &ago(None, None)), Some(vec!["big".to_string()]), "nothing used since the start");
        // another one used meanwhile counts, loaded or not; one on the CPU never does
        assert_eq!(default_back(&units, "def", ROOM, after, &ago(Some(301), Some(20))), None);
        units[2].cpu = true;
        assert!(default_back(&units, "def", ROOM, after, &ago(Some(301), Some(20))).is_some());
        // a kept voice it doesn't fit beside goes, too
        units[2].cpu = false;
        (units[1].loaded, units[2].loaded) = (false, true);
        assert_eq!(default_back(&units, "def", ROOM, after, &ago(None, Some(301))), Some(vec!["voice".to_string()]));
        units[0].loaded = true;
        assert_eq!(default_back(&units, "def", ROOM, after, &ago(None, None)), None, "it's there already");
    }

    #[test]
    fn too_big_for_the_card_says_so() {
        let units = [u("giant", 30.0, false, Policy::Auto, false, 0)];
        assert!(plan(&units, "giant", ROOM, true).unwrap_err().contains("VRAM"));
    }

    #[test]
    fn a_model_on_the_cpu_is_never_in_the_way() {
        let mut ear = u("ear", 0.0, false, Policy::Auto, false, 0);
        ear.cpu = true;
        let big = u("big", 11.0, true, Policy::Keep, true, 5);
        assert_eq!(plan(&[big.clone(), ear.clone()], "ear", ROOM, true), Ok(vec![]), "beside a large model, even a kept one");
        ear.loaded = true;
        let mut other = u("other", 11.0, true, Policy::Auto, false, 5);
        assert_eq!(plan(&[ear.clone(), other.clone()], "other", ROOM, true), Ok(vec![]), "a large model leaves it be");
        other.loaded = true;
        assert!(crowding(&[ear, other]).is_empty());
    }
}
