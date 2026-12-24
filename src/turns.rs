//! Whose turn it is on the GPU when apps want different models.
//!
//! - Asking for the model that's loaded never waits.
//! - A model another app is using, or used in the last `hold`, stays: the request that would push it out waits.
//!   An app never waits for itself.
//! - An app can say it's working (a session): its models stay between its requests too, until it says it's done, its
//!   process ends, it stops renewing, or it hasn't used a model for a while.
//! - Sharing (the usual way): after `turn` a waiting request gets in anyway, so a busy app can't keep the GPU for good.
//!   One app at a time: it waits until the other app is done.
//! - First come, first served among those that may go. The user can let one in from the panel.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How one app has used one model.
#[derive(Clone, Debug, Default)]
pub struct AppUse {
    pub inflight: usize,
    pub last: Option<Instant>,
}

/// An app that said it's working.
#[derive(Clone, Debug)]
pub struct Session {
    pub app: String,
    /// ends unless renewed by then
    pub until: Instant,
    /// the app's process: when it ends, so does the session
    pub pid: Option<u32>,
    pub started: Instant,
}

/// A session of an app that hasn't used a model for this long no longer holds anyone up.
pub const SESSION_IDLE: Duration = Duration::from_secs(600);

/// A request waiting to load its model.
#[derive(Clone, Debug)]
pub struct Ticket {
    pub n: u64,
    pub app: String,
    pub model: String,
    pub since: Instant,
    /// nothing is in its way (it may still be behind an earlier one)
    pub ready: bool,
    /// the apps it waits for
    pub waits_for: Vec<String>,
    /// the user let it in
    pub pushed: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Rules {
    pub hold: Duration,
    pub one_app: bool,
}

impl Rules {
    /// The longest a request waits when sharing.
    pub fn turn(&self) -> Duration {
        (self.hold * 2).max(Duration::from_secs(60))
    }
}

/// The apps `me` has to wait for before the models in `victims` may be pushed out. Empty: go ahead.
/// `uses`: per model, how each app has used it. `alive`: is that process still there.
pub fn waits_for(
    me: &str,
    victims: &[String],
    uses: &HashMap<String, HashMap<String, AppUse>>,
    sessions: &[Session],
    rules: Rules,
    waited: Duration,
    alive: &dyn Fn(u32) -> bool,
) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    if victims.is_empty() {
        return out;
    }
    let mut add = |a: &str| {
        if a != me && !out.iter().any(|x| x == a) {
            out.push(a.to_string());
        }
    };
    let now = Instant::now();
    let last_of = |app: &str| uses.values().filter_map(|m| m.get(app)).filter_map(|u| if u.inflight > 0 { Some(now) } else { u.last }).max();
    for s in sessions {
        let recent = last_of(&s.app).unwrap_or(s.started).max(s.started);
        if s.until > now && now.duration_since(recent) < SESSION_IDLE && s.pid.is_none_or(alive) {
            add(&s.app);
        }
    }
    let had_enough = !rules.one_app && (rules.hold.is_zero() || waited >= rules.turn());
    if !had_enough {
        // one app at a time without a hold still lets an app finish what it's doing
        for m in victims.iter().filter_map(|v| uses.get(v)) {
            for (app, u) in m {
                if u.inflight > 0 || u.last.is_some_and(|t| now.duration_since(t) < rules.hold) {
                    add(app);
                }
            }
        }
    }
    out.sort();
    out
}

/// May ticket `n` go now? It's ready (or let in), and no earlier one is.
pub fn may_go(queue: &[Ticket], n: u64) -> bool {
    let Some(me) = queue.iter().find(|t| t.n == n) else { return true };
    if me.pushed {
        return true;
    }
    me.ready && !queue.iter().any(|t| t.n < n && (t.ready || t.pushed))
}

/// An app's name as it may appear in the panel: printable, short.
pub fn clean_name(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uses(list: &[(&str, &str, usize, Option<u64>)]) -> HashMap<String, HashMap<String, AppUse>> {
        let mut m: HashMap<String, HashMap<String, AppUse>> = HashMap::new();
        for (model, app, inflight, ago) in list {
            m.entry(model.to_string()).or_default().insert(app.to_string(), AppUse { inflight: *inflight, last: ago.map(|s| Instant::now() - Duration::from_secs(s)) });
        }
        m
    }
    const SHARE: Rules = Rules { hold: Duration::from_secs(60), one_app: false };
    const ONE: Rules = Rules { hold: Duration::from_secs(60), one_app: true };
    fn who(me: &str, u: &HashMap<String, HashMap<String, AppUse>>, s: &[Session], r: Rules, waited: u64) -> Vec<String> {
        waits_for(me, &["big".to_string()], u, s, r, Duration::from_secs(waited), &|pid| pid != 99)
    }
    fn session(app: &str, pid: u32) -> Session {
        Session { app: app.into(), until: Instant::now() + Duration::from_secs(120), pid: Some(pid), started: Instant::now() }
    }

    #[test]
    fn an_app_never_waits_for_itself() {
        let u = uses(&[("big", "chat", 0, Some(2))]);
        assert!(who("chat", &u, &[], SHARE, 0).is_empty());
        assert_eq!(who("code", &u, &[], SHARE, 0), ["chat"]);
        // two apps used it: the other one still counts
        let u = uses(&[("big", "chat", 0, Some(2)), ("big", "code", 1, None)]);
        assert_eq!(who("chat", &u, &[], SHARE, 0), ["code"]);
        // its own session isn't in its way either
        assert!(who("chat", &uses(&[]), &[session("chat", 1)], ONE, 0).is_empty());
    }

    #[test]
    fn the_hold_ends_and_a_busy_app_cant_keep_it_forever() {
        assert!(who("code", &uses(&[("big", "chat", 0, Some(61))]), &[], SHARE, 0).is_empty(), "not used for a minute");
        let busy = uses(&[("big", "chat", 1, Some(1))]);
        assert_eq!(who("code", &busy, &[], SHARE, 119), ["chat"]);
        assert!(who("code", &busy, &[], SHARE, 120).is_empty(), "its turn");
        assert_eq!(who("code", &busy, &[], ONE, 5000), ["chat"], "one app at a time: until it's done");
        let none = Rules { hold: Duration::ZERO, one_app: false };
        assert!(who("code", &busy, &[], none, 0).is_empty(), "no hold: straight through");
        // a model nobody has to give up never waits
        assert!(waits_for("code", &[], &busy, &[session("chat", 1)], ONE, Duration::ZERO, &|_| true).is_empty());
    }

    #[test]
    fn a_session_holds_between_requests_and_ends_by_itself() {
        let quiet = uses(&[("big", "agent", 0, Some(300))]);
        assert_eq!(who("chat", &quiet, &[session("agent", 1)], SHARE, 5000), ["agent"], "working, though between requests");
        assert!(who("chat", &quiet, &[session("agent", 99)], SHARE, 0).is_empty(), "its process is gone");
        let mut s = session("agent", 1);
        s.until = Instant::now() - Duration::from_secs(1);
        assert!(who("chat", &quiet, &[s], SHARE, 0).is_empty(), "not renewed");
        let mut s = session("agent", 1);
        s.started = Instant::now() - Duration::from_secs(3600);
        assert!(who("chat", &uses(&[("big", "agent", 0, Some(700))]), &[s], SHARE, 0).is_empty(), "renewed, but unused for 10 minutes");
    }

    #[test]
    fn first_come_first_served_among_those_that_may_go() {
        let t = |n: u64, ready: bool| Ticket { n, app: "a".into(), model: "m".into(), since: Instant::now(), ready, waits_for: vec![], pushed: false };
        let mut q = vec![t(1, false), t(2, true), t(3, true)];
        assert!(!may_go(&q, 1) && may_go(&q, 2) && !may_go(&q, 3), "the first is blocked, so the second goes");
        q[0].ready = true;
        assert!(may_go(&q, 1) && !may_go(&q, 2));
        q[2].pushed = true;
        assert!(may_go(&q, 3), "the user let it in");
    }

    #[test]
    fn names_are_safe_to_show() {
        assert_eq!(clean_name("  Qwen Chat\r\nX-Evil: 1 "), "Qwen ChatX-Evil: 1");
        assert_eq!(clean_name(&"x".repeat(300)).len(), 40);
    }
}
