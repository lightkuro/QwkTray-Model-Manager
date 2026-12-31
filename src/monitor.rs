//! What the panel shows and what the alerts watch: one poll's readings, the speed history of finished requests,
//! and the slowdown / thrashing / memory checks.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::strata::{Metrics, Server};
use crate::sys::{Gpu, GpuMem, Ram};
use crate::{BarInfo, TileInfo};

#[derive(Clone, Default)]
pub struct Sample {
    pub health: Option<Server>,
    pub metrics: Option<Metrics>,
    pub gpu: Option<Gpu>,
    pub gpu_name: String,
    pub ram: Ram,
    /// how busy the CPU is (%), and its temperature (°C) with the program that reads it
    pub cpu: Option<f64>,
    pub cpu_temp: Option<(u32, &'static str)>,
    /// what the models running here take of the VRAM, RAM and CPU (None: none is running)
    pub models: Option<crate::sys::Models>,
    /// Windows' GPU memory counters (whole card, and Qwen's engine alone)
    pub mem: Option<GpuMem>,
    /// GiB of Qwen's GPU memory that moved to shared (system) memory since it loaded
    pub spill: f64,
}

impl Sample {
    /// VRAM other apps use (everything but Qwen's engine), and the card's size.
    pub fn others_vram(&self) -> Option<(f64, f64)> {
        let g = self.gpu.filter(|g| g.total > 0.0)?;
        let qwen = self.mem.and_then(|m| m.qwen_dedicated).unwrap_or(0.0);
        Some(((g.used - qwen).max(0.0), g.total))
    }
}

/// Spill worth a dot by VRAM (amber), and a lot of it (red), in GiB.
pub const SPILL_WARN: f64 = 0.5;
pub const SPILL_BAD: f64 = 1.5;

pub fn spill_flag(gib: f64) -> i32 {
    if gib >= SPILL_BAD { 2 } else if gib >= SPILL_WARN { 1 } else { 0 }
}

/// Notices Qwen's GPU memory spilling into shared system memory: Windows moving its VRAM out when another app
/// needs room, or the driver's "sysmem fallback". Strata keeps its RAM expert pool where the GPU can read it,
/// which already counts as shared, so what matters is growth over the level it had settled at after loading.
pub struct SpillWatch {
    loaded_at: Option<Instant>,
    base: Option<f64>,
}

impl SpillWatch {
    pub fn new() -> Self {
        SpillWatch { loaded_at: None, base: None }
    }

    /// GiB spilled now.
    pub fn update(&mut self, s: &Sample, loaded: bool) -> f64 {
        let qwen = s.mem.and_then(|m| m.qwen_shared);
        let (true, Some(q)) = (loaded, qwen) else {
            self.loaded_at = None;
            self.base = None;
            return 0.0;
        };
        if self.loaded_at.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(20) {
            return 0.0; // still settling after the load
        }
        let base = self.base.map_or(q, |b| b.min(q));
        self.base = Some(base);
        (q - base).max(0.0)
    }
}

/// One finished request worth judging speed by.
#[derive(Clone, Copy, Debug)]
pub struct Point {
    pub tok_s: f64,
    pub hit: Option<f64>,
    pub file_mb: f64,
    pub ctx: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    Normal,
    /// slower than usual, explained by a much longer context
    LongContext,
    /// slower than usual, the expert cache found fewer experts in VRAM
    CacheMissing,
    /// slower than usual, no clear cause
    Slow,
    /// experts were read from disk: RAM is too full to hold them (thrashing)
    Disk,
}

pub struct Speed {
    pub points: VecDeque<Point>,
    last_id: Option<String>,
    pub verdict: Verdict,
    pub baseline: Option<f64>,
    pub baseline_hit: Option<f64>,
    /// how fast this model's last answer was, from an earlier run
    pub remembered: Option<f64>,
    /// this model's speed with an 8K context, when it was tested (speedtest.rs)
    pub tested: Option<f64>,
}

/// Below this share of its 8K speed, an answer counts as slowed down.
pub const SLOWED: f64 = 0.7;

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    Some(v[v.len() / 2])
}

impl Speed {
    pub fn new() -> Self {
        Speed { points: VecDeque::new(), last_id: None, verdict: Verdict::Normal, baseline: None, baseline_hit: None, remembered: None, tested: None }
    }

    /// Take in the newest requests; returns the verdict for each new one (oldest first).
    pub fn update(&mut self, m: &Metrics) -> Vec<(Point, Verdict)> {
        let first = self.last_id.is_none();
        let mut fresh = vec![];
        for r in &m.requests {
            if Some(&r.id) == self.last_id.as_ref() {
                break;
            }
            fresh.push(r.clone());
        }
        if let Some(r) = m.requests.first() {
            self.last_id = Some(r.id.clone());
        }
        let mut out = vec![];
        for r in fresh.into_iter().rev() {
            let Some(tok_s) = r.decode_tok_s.filter(|_| r.output_tokens >= 16) else { continue };
            let p = Point { tok_s, hit: r.hit_rate, file_mb: r.file_mb.unwrap_or(0.0), ctx: r.context };
            let v = self.judge(&p);
            self.points.push_back(p);
            while self.points.len() > 24 {
                self.points.pop_front();
            }
            self.verdict = v;
            if !first {
                out.push((p, v));
            }
        }
        out
    }

    fn judge(&mut self, p: &Point) -> Verdict {
        let recent: Vec<&Point> = self.points.iter().rev().take(10).collect();
        self.baseline = median(recent.iter().map(|q| q.tok_s).collect()).filter(|_| recent.len() >= 3);
        self.baseline_hit = median(recent.iter().filter_map(|q| q.hit).collect()).filter(|_| recent.len() >= 3);
        let base_ctx = median(recent.iter().map(|q| q.ctx as f64).collect()).unwrap_or(0.0);
        if p.file_mb >= 64.0 {
            return Verdict::Disk;
        }
        let Some(base) = self.baseline else { return Verdict::Normal };
        if p.tok_s >= base * 0.6 {
            return Verdict::Normal;
        }
        if let (Some(h), Some(bh)) = (p.hit, self.baseline_hit) {
            if h < bh - 0.15 {
                return Verdict::CacheMissing;
            }
        }
        if p.ctx as f64 > base_ctx * 2.0 && p.ctx > 16_000 {
            return Verdict::LongContext;
        }
        Verdict::Slow
    }

    /// The speed to show: of the answer being written (true), else of the last one.
    fn now(&self, m: Option<&Metrics>) -> Option<(f64, bool)> {
        match m.and_then(|m| m.live_tok_s).filter(|v| *v > 0.0) {
            Some(v) => Some((v, true)),
            None => self.last().map(|p| (p.tok_s, false)),
        }
    }

    /// `v` against the model's benchmark (1.0: as fast).
    pub fn share(&self, v: f64) -> Option<f64> {
        self.tested.filter(|t| *t > 0.0).map(|t| v / t)
    }

    pub fn last(&self) -> Option<Point> {
        self.points.back().copied()
    }

    /// A small line of the last answers' speeds for the Speed tile (Path commands in a 34×16 box).
    pub fn spark(&self) -> String {
        let pts: Vec<f64> = self.points.iter().rev().take(12).rev().map(|p| p.tok_s).collect();
        if pts.len() < 2 {
            return String::new();
        }
        let max = pts.iter().cloned().fold(1.0, f64::max);
        let step = 33.0 / (pts.len() - 1) as f64;
        pts.iter()
            .enumerate()
            .map(|(i, v)| format!("{} {:.1} {:.1}", if i == 0 { "M" } else { "L" }, 0.5 + i as f64 * step, 15.0 - v / max * 13.0))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Memory warnings with hysteresis: once fired, quiet until the level drops 5 points below the threshold.
pub struct MemoryWatch {
    ram_armed: bool,
    vram_armed: bool,
    last_slow: Option<Instant>,
}

impl MemoryWatch {
    pub fn new() -> Self {
        MemoryWatch { ram_armed: true, vram_armed: true, last_slow: None }
    }

    /// Returns (title, text) for each warning due now.
    pub fn check(&mut self, s: &Sample, services_loaded: bool, pct: u32) -> Vec<(String, String)> {
        let mut out = vec![];
        let t = pct as f64;
        if s.ram.total > 0.0 {
            let p = s.ram.used / s.ram.total * 100.0;
            if p >= t && self.ram_armed {
                self.ram_armed = false;
                out.push((
                    format!("RAM almost full ({p:.0}%)"),
                    format!("{:.1} of {:.1} GB in use. The model may start reading experts from disk, which is much slower.", s.ram.used, s.ram.total),
                ));
            } else if p < t - 5.0 {
                self.ram_armed = true;
            }
        }
        // Strata's expert cache fills VRAM on purpose, and so does a voice or image model the tray loaded: only other
        // apps' use is news.
        if let Some((others, total)) = s.others_vram().filter(|_| !services_loaded) {
            let p = others / total * 100.0;
            if p >= t && self.vram_armed {
                self.vram_armed = false;
                out.push((
                    format!("VRAM almost full ({p:.0}%)"),
                    format!("Other apps use {others:.1} of {total:.1} GB. The model will load slowly, fail to load, or slow down until that's freed."),
                ));
            } else if p < t - 5.0 {
                self.vram_armed = true;
            }
        }
        out
    }

    /// At most one slowdown notification every 5 minutes.
    pub fn slow_due(&mut self) -> bool {
        if self.last_slow.map(|t| t.elapsed() < Duration::from_secs(300)).unwrap_or(false) {
            return false;
        }
        self.last_slow = Some(Instant::now());
        true
    }
}

pub fn verdict_text(v: Verdict, p: &Point, base: Option<f64>) -> Option<(String, String)> {
    let usual = base.map(|b| format!(" (usually {b:.0})")).unwrap_or_default();
    match v {
        Verdict::Normal | Verdict::LongContext => None,
        Verdict::Disk => Some((
            "The model is thrashing".into(),
            format!("It read {:.0} MB of experts from disk for the last answer ({:.0} tok/s{usual}). RAM is too full to hold them; close some apps.", p.file_mb, p.tok_s),
        )),
        Verdict::CacheMissing => Some((
            "The model slowed down".into(),
            format!("{:.0} tok/s{usual}: the expert cache found fewer experts in VRAM ({:.0}% hits). Another app may be using VRAM.", p.tok_s, p.hit.unwrap_or(0.0) * 100.0),
        )),
        Verdict::Slow => Some(("The model slowed down".into(), format!("The last answer ran at {:.0} tok/s{usual}.", p.tok_s))),
    }
}

/// What's read from disk while answering now (MB/s): experts that RAM can't hold.
fn disk_now(m: Option<&Metrics>) -> f64 {
    m.map(|m| m.disk_read_mb).unwrap_or(0.0)
}

/// The Speed and Performance hover text: how fast, against its benchmark, and then what slows it down, a line each.
fn speed_tip(speed: &Speed, m: Option<&Metrics>) -> String {
    let Some((v, live)) = speed.now(m) else { return String::new() };
    let avg = speed.baseline.map(|b| format!(" (avg {b:.0} tok/s)")).unwrap_or_default();
    let mut lines = vec![format!("{}: {v:.0} tok/s{avg}", if live { "Answering now" } else { "Last answer" })];
    let share = speed.share(v);
    if let (Some(s), Some(t)) = (share, speed.tested) {
        lines.push(format!("Performance: {:.0}% (benchmark: {t:.0} tok/s)", s * 100.0));
    }
    let last = speed.last();
    let long = last.filter(|p| p.ctx > 16_000 && (speed.verdict == Verdict::LongContext || share.is_some_and(|s| s < SLOWED)));
    if disk_now(m) >= 100.0 {
        lines.push(format!("Reading {:.0} MB/s from disk: RAM can't hold the experts. Close some apps.", disk_now(m)));
    } else if let (Verdict::Disk, Some(p)) = (speed.verdict, last) {
        lines.push(format!("It read {:.0} MB of experts from disk: RAM is too full. Close some apps.", p.file_mb));
    } else if let (Verdict::CacheMissing, Some(h)) = (speed.verdict, last.and_then(|p| p.hit)) {
        lines.push(format!("Fewer experts were in VRAM ({:.0}%): another app may be using it.", h * 100.0));
    } else if let Some(p) = long {
        lines.push(format!("Likely cause: a long context ({} tokens in use)", fmt_tokens(p.ctx)));
    }
    lines.join("\n")
}

pub fn fmt_tokens(t: u64) -> String {
    if t >= 10_000 {
        format!("{}K", (t as f64 / 1024.0).round() as u64)
    } else if t >= 1024 {
        format!("{:.1}K", t as f64 / 1024.0)
    } else {
        t.to_string()
    }
}

pub fn fmt_uptime(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h {}m", s / 3600, (s % 3600) / 60),
        _ => format!("{}d {}h", s / 86400, (s % 86400) / 3600),
    }
}

fn level(pct: f64, warn: f64, bad: f64) -> i32 {
    if pct >= bad { 2 } else if pct >= warn { 1 } else { 0 }
}

pub fn fmt_ago(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    match s {
        0..=9 => "just now".into(),
        10..=59 => format!("{s}s ago"),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86399 => format!("{}h {}m ago", s / 3600, (s % 3600) / 60),
        _ => format!("{}d ago", s / 86400),
    }
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// One item's figures in every form the panel draws it.
struct Reading {
    label: String,
    /// the small bar's label: with the size ("RAM (32 GB)") when the item's Size option is on
    cap_label: String,
    fraction: f32,
    /// the big bar: "11.4" bold, then " / 12.0 GB"
    value: String,
    total: String,
    /// on a small bar, and as a number
    short: String,
    number: String,
    level: i32,
    known: bool,
    tip: String,
    spark: String,
}

impl Reading {
    fn unknown(label: &str, tip: &str) -> Reading {
        Reading {
            label: label.into(),
            cap_label: label.into(),
            fraction: 0.0,
            value: "—".into(),
            total: String::new(),
            short: "—".into(),
            number: "—".into(),
            level: 0,
            known: false,
            tip: tip.into(),
            spark: String::new(),
        }
    }
}

fn gb(v: f64) -> String {
    if v >= 100.0 { format!("{v:.0}") } else { format!("{v:.1}") }
}

fn reading(key: &str, sub: bool, s: &Sample, speed: &Speed, loaded: bool, live: bool, pct: f64) -> Reading {
    let m = s.metrics.as_ref().filter(|_| live);
    let size_reading = |label: &str, used: f64, total: f64, lvl: i32, tip: String| Reading {
        label: label.into(),
        cap_label: if sub { format!("{label} ({:.0} GB)", total) } else { label.into() },
        fraction: (used / total) as f32,
        value: gb(used),
        total: format!(" / {} GB", gb(total)),
        short: format!("{} GB", gb(used)),
        number: if sub { format!("{}/{:.0} GB", gb(used), total) } else { format!("{} GB", gb(used)) },
        level: lvl,
        known: true,
        tip,
        spark: String::new(),
    };
    let percent = |label: &str, p: f64, lvl: i32, tip: String| Reading {
        label: label.into(),
        cap_label: label.into(),
        fraction: (p / 100.0) as f32,
        value: format!("{p:.0}%"),
        total: String::new(),
        short: format!("{p:.0}%"),
        number: format!("{p:.0}%"),
        level: lvl,
        known: true,
        tip,
        spark: String::new(),
    };
    match key {
        "vram" => match s.gpu.filter(|g| g.total > 0.0) {
            Some(g) => {
                let (others, _) = s.others_vram().unwrap_or((g.used, g.total));
                let qwen = s.mem.and_then(|m| m.qwen_dedicated);
                let mut tip = format!("{}: {:.1} of {:.1} GB.", s.gpu_name, g.used, g.total);
                match qwen {
                    Some(q) => tip += &format!(" The model {q:.1} GB, other apps {others:.1} GB."),
                    None if live => tip += " The model isn't loaded, so this is other apps' use.",
                    None => tip += " No model is running, so this is other apps' use.",
                }
                if loaded {
                    tip += " Strata and Basalt fill free VRAM with experts on purpose, so near-full is normal with them.";
                }
                if let Some(m) = s.mem {
                    tip += &format!(" Shared GPU memory: {:.1} GB.", m.shared);
                }
                if s.spill >= SPILL_WARN {
                    tip = format!("Spilling: {:.1} GB of the model's VRAM moved to shared system memory, so answers are slower. Something else probably took VRAM; once it's freed, Unload then Load puts it back.\n\n{tip}", s.spill);
                }
                // amber/red only for what other apps take
                size_reading("VRAM", g.used, g.total, level(others / g.total * 100.0, pct, 97.0), tip)
            }
            None => Reading::unknown("VRAM", "No GPU readings"),
        },
        "ram" if s.ram.total > 0.0 => size_reading(
            "RAM",
            s.ram.used,
            s.ram.total,
            level(s.ram.used / s.ram.total * 100.0, pct, 97.0),
            format!("{:.1} of {:.1} GB. If RAM fills up, the system swaps and the model reads experts from disk, which is much slower.", s.ram.used, s.ram.total),
        ),
        "ram" => Reading::unknown("RAM", ""),
        "context" => {
            let used = m.and_then(|m| m.ctx_now.or(m.requests.first().map(|r| r.context)));
            let running = m.map(|m| m.ctx_now.is_some()).unwrap_or(false);
            match (m.and_then(|m| m.max_context).filter(|x| *x > 0), used) {
                (Some(x), u) => {
                    let u = u.unwrap_or(0);
                    Reading {
                        label: "Context".into(),
                        cap_label: if sub { format!("Context ({})", fmt_tokens(x)) } else { "Context".into() },
                        fraction: (u as f64 / x as f64).min(1.0) as f32,
                        value: fmt_tokens(u),
                        total: format!(" / {}", fmt_tokens(x)),
                        short: fmt_tokens(u),
                        number: if sub { format!("{}/{}", fmt_tokens(u), fmt_tokens(x)) } else { fmt_tokens(u) },
                        level: level(u as f64 / x as f64 * 100.0, 85.0, 97.0),
                        known: true,
                        tip: if running {
                            format!("{u} tokens in the request running now, of {x} the model holds.")
                        } else if u > 0 {
                            format!("The last request used {u} tokens (prompt and answer), of {x} the model holds.")
                        } else {
                            "No requests yet.".into()
                        },
                        spark: String::new(),
                    }
                }
                _ => Reading::unknown("Context", "Shown while the server runs."),
            }
        }
        "shared" => match s.mem {
            Some(m) => {
                let limit = (s.ram.total / 2.0).max(1.0); // Windows lets a card borrow up to half the RAM
                let mut tip = format!("System RAM the graphics card uses: {:.1} GB of up to {limit:.0} GB.", m.shared);
                if let Some(q) = m.qwen_shared {
                    tip += &format!(" The model {q:.1} GB: mostly its expert pool in RAM, which the GPU reads over PCIe. That part is normal.");
                }
                if s.spill >= 0.1 {
                    tip += &format!(" {:.1} GB of the model's VRAM has spilled here since it loaded, so answers are slower. Something else probably took VRAM; Unload then Load fixes it once that's freed.", s.spill);
                } else if loaded {
                    tip += " No spill: nothing has moved out of VRAM since loading.";
                }
                Reading {
                    label: "GPU shared".into(),
                    cap_label: "GPU shared".into(),
                    fraction: (m.shared / limit).min(1.0) as f32,
                    value: gb(m.shared),
                    total: if s.spill >= 0.1 { format!(" +{:.1} spill", s.spill) } else { " GB".into() },
                    short: format!("{} GB", gb(m.shared)),
                    number: if s.spill >= 0.1 { format!("+{:.1} spill", s.spill) } else { format!("{} GB", gb(m.shared)) },
                    level: spill_flag(s.spill),
                    known: true,
                    tip,
                    spark: String::new(),
                }
            }
            None => Reading::unknown("GPU shared", if cfg!(windows) { "Windows' GPU counters aren't available." } else { "The graphics driver doesn't say." }),
        },
        "gpu" => match s.gpu.and_then(|g| g.util) {
            Some(u) => percent("GPU load", u as f64, 0, format!("{} utilization", s.gpu_name)),
            None => Reading::unknown("GPU load", if cfg!(windows) { "Strata reports it while it runs." } else { "The graphics driver gives none." }),
        },
        "cache" => match speed.last().and_then(|p| p.hit).filter(|_| live) {
            Some(h) => percent(
                "Expert cache",
                h * 100.0,
                if speed.verdict == Verdict::CacheMissing { 1 } else { 0 },
                "Experts found in VRAM during the last answer. Lower means more are fetched from RAM over PCIe (slower); experts read from disk mean RAM is full.".into(),
            ),
            None => Reading::unknown("Expert cache", "Hit rate of the expert cache. Shows after the first answer."),
        },
        "speed" => {
            let Some((v, _)) = speed.now(m) else {
                // nothing since the tray started or the model was picked: what's known from before
                let (label, v, tip) = match (speed.remembered, speed.tested) {
                    (Some(v), _) => ("Last speed", v, format!("This model's last answer: {v:.0} tok/s")),
                    (None, Some(v)) => ("Benchmark", v, format!("This model's benchmark: {v:.0} tok/s\nIts own answers show here after the first one.")),
                    _ => return Reading::unknown("Speed", "Tokens per second of answers. Shows after the first one."),
                };
                return Reading {
                    value: format!("{v:.0}"),
                    total: " tok/s".into(),
                    short: format!("{v:.0} tok/s"),
                    number: format!("{v:.0} tok/s"),
                    known: true,
                    ..Reading::unknown(label, &tip)
                };
            };
            let slowed = speed.share(v).filter(|s| *s < SLOWED);
            let lvl = match speed.verdict {
                _ if disk_now(m) >= 100.0 => 2,
                Verdict::Disk => 2,
                Verdict::Slow | Verdict::CacheMissing => 1,
                _ if slowed.is_some() => 1,
                _ => 0,
            };
            Reading {
                label: match slowed {
                    _ if !loaded => "Last speed".into(),
                    Some(s) => format!("Speed · {:.0}%", s * 100.0),
                    None => "Speed".into(),
                },
                cap_label: "Speed".into(),
                fraction: 0.0,
                value: format!("{v:.0}"),
                total: " tok/s".into(),
                short: format!("{v:.0} tok/s"),
                number: format!("{v:.0} tok/s"),
                level: lvl,
                known: true,
                tip: speed_tip(speed, m),
                spark: if sub && slowed.is_none() { speed.spark() } else { String::new() }, // the share needs the room
            }
        }
        // the same against the model's own benchmark: "101%", or "63 / 63 tok/s"
        "perf" => {
            let Some(best) = speed.tested.filter(|t| *t > 0.0) else {
                return Reading::unknown("Performance", "How close answers come to this model's best speed.\nBenchmark it first: Settings › Models.");
            };
            let Some((v, _)) = speed.now(m) else {
                return Reading::unknown("Performance", &format!("Shows after the first answer.\nBenchmark: {best:.0} tok/s"));
            };
            let share = v / best;
            let shown = if sub { format!("{v:.0}/{best:.0} tok/s") } else { format!("{:.0}%", share * 100.0) };
            Reading {
                label: "Performance".into(),
                cap_label: "Performance".into(),
                fraction: share.clamp(0.0, 1.0) as f32,
                value: if sub { format!("{v:.0}") } else { format!("{:.0}%", share * 100.0) },
                total: if sub { format!(" / {best:.0} tok/s") } else { String::new() },
                short: shown.clone(),
                number: shown,
                level: if disk_now(m) >= 100.0 || speed.verdict == Verdict::Disk { 2 } else if share < SLOWED { 1 } else { 0 },
                known: true,
                tip: speed_tip(speed, m),
                spark: String::new(),
            }
        }
        "temp" => match s.gpu.and_then(|g| g.temp) {
            Some(t) => {
                let shown = if sub { format!("{:.0}°F", t as f64 * 9.0 / 5.0 + 32.0) } else { format!("{t}°C") };
                Reading {
                    label: "GPU temp".into(),
                    cap_label: "GPU temp".into(),
                    fraction: 0.0,
                    value: shown.clone(),
                    total: String::new(),
                    short: shown.clone(),
                    number: shown,
                    level: level(t as f64, 80.0, 87.0),
                    known: true,
                    tip: format!("{} temperature", s.gpu_name),
                    spark: String::new(),
                }
            }
            None => Reading::unknown("GPU temp", if cfg!(windows) { "Strata reports it while it runs." } else { "The graphics driver gives none." }),
        },
        "hotspot" => match s.gpu.and_then(|g| g.hotspot) {
            Some(t) => {
                let shown = if sub { format!("{:.0}°F", t as f64 * 9.0 / 5.0 + 32.0) } else { format!("{t}°C") };
                let die = if s.gpu_name.is_empty() { "GPU".to_string() } else { s.gpu_name.clone() };
                Reading {
                    label: "GPU hotspot".into(),
                    cap_label: "GPU hotspot".into(),
                    fraction: 0.0,
                    value: shown.clone(),
                    total: String::new(),
                    short: shown.clone(),
                    number: shown,
                    level: level(t as f64, 85.0, 95.0),
                    known: true,
                    tip: format!("Hottest point on the {die} die (hotspot), read from the NVIDIA driver."),
                    spark: String::new(),
                }
            }
            None => Reading::unknown("GPU hotspot", "Read live from the NVIDIA driver; needs an NVIDIA card."),
        },
        "cpu" => match s.cpu {
            Some(p) => percent("CPU load", p, 0, "How busy the processor is, all cores together.".into()),
            None => Reading::unknown("CPU load", "Shows in a moment."),
        },
        "cputemp" => match s.cpu_temp {
            Some((t, via)) => {
                let shown = if sub { format!("{:.0}°F", t as f64 * 9.0 / 5.0 + 32.0) } else { format!("{t}°C") };
                Reading {
                    value: shown.clone(),
                    short: shown.clone(),
                    number: shown,
                    level: level(t as f64, 85.0, 95.0),
                    known: true,
                    ..Reading::unknown("CPU temp", &format!("Processor temperature, from {via}."))
                }
            }
            None if cfg!(unix) => Reading::unknown("CPU temp", "The kernel has no temperature sensor for this processor."),
            None => Reading::unknown("CPU temp", "Windows can't read it by itself. Turn on CPU temperature in Settings › Extensions, or run one of these:\nMSI Afterburner (tick CPU temperature under Monitoring)\nHWiNFO (turn on Shared Memory Support)\nCore Temp"),
        },
        "last" => match m.and_then(|m| m.requests.first()) {
            Some(r) => {
                let end = r.time + r.duration_s;
                let shown = if sub { crate::win::local_clock(end) } else { fmt_ago(now() - end) };
                let speed = r.decode_tok_s.map(|t| format!(" at {t:.0} tok/s")).unwrap_or_default();
                Reading {
                    label: "Last request".into(),
                    cap_label: "Last request".into(),
                    fraction: 0.0,
                    value: shown.clone(),
                    total: String::new(),
                    short: shown.clone(),
                    number: shown,
                    level: 0,
                    known: true,
                    tip: format!(
                        "Finished {} ({}). {} tokens in, {} out, {:.1} s{speed}.",
                        if sub { fmt_ago(now() - end) } else { crate::win::local_clock(end) },
                        if sub { "ago" } else { "at" },
                        fmt_tokens(r.context.saturating_sub(r.output_tokens)),
                        r.output_tokens,
                        r.duration_s
                    )
                    .replace("ago (ago)", "ago")
                    .replace(" (at)", ""),
                    spark: String::new(),
                }
            }
            None => Reading::unknown("Last request", if live { "No requests since the server started." } else { "Shown while the server runs." }),
        },
        "requests" => match m {
            Some(m) => {
                let v = if m.running > 0 || m.queued > 0 {
                    format!("{} active{}", m.running, if m.queued > 0 { format!(" +{}", m.queued) } else { String::new() })
                } else {
                    m.total_requests.to_string()
                };
                Reading {
                    label: "Requests".into(),
                    cap_label: "Requests".into(),
                    fraction: 0.0,
                    value: v.clone(),
                    total: String::new(),
                    short: v.clone(),
                    number: v,
                    level: 0,
                    known: true,
                    tip: format!("{} answered since the server started; {} running, {} waiting.", m.total_requests, m.running, m.queued),
                    spark: String::new(),
                }
            }
            None => Reading::unknown("Requests", "Shown while the server runs."),
        },
        "uptime" => match m.and_then(|m| m.started) {
            Some(st) => {
                let v = fmt_uptime(now() - st);
                Reading {
                    label: "Uptime".into(),
                    cap_label: "Uptime".into(),
                    fraction: 0.0,
                    value: v.clone(),
                    total: String::new(),
                    short: v.clone(),
                    number: v,
                    level: 0,
                    known: true,
                    tip: "How long the server has been running.".into(),
                    spark: String::new(),
                }
            }
            None => Reading::unknown("Uptime", "Shown while the server runs."),
        },
        _ => Reading::unknown(key, ""),
    }
}

/// Made-up readings for the preview in Settings › Panel.
pub fn example() -> (Sample, Speed) {
    use crate::strata::Req;
    let t = now();
    let mut speed = Speed::new();
    let mut reqs: Vec<Req> = vec![];
    for (i, tok) in [41.0, 44.0, 40.0, 43.0, 45.0, 42.0].iter().enumerate() {
        reqs.insert(0, Req {
            id: format!("ex{i}"),
            decode_tok_s: Some(*tok),
            hit_rate: Some(0.94),
            file_mb: Some(0.0),
            context: 12_400,
            output_tokens: 600,
            time: t - 140.0,
            duration_s: 16.0,
        });
        speed.update(&Metrics { requests: reqs.clone(), ..Default::default() });
    }
    let metrics = Metrics {
        max_context: Some(65_536),
        total_requests: 37,
        requests: reqs,
        gpu: Some(Gpu { used: 11.4, total: 12.0, temp: Some(61), hotspot: Some(84), util: Some(38) }),
        started: Some(t - 3.0 * 3600.0 - 1260.0),
        ..Default::default()
    };
    let sample = Sample {
        health: None,
        gpu: metrics.gpu,
        metrics: Some(metrics),
        gpu_name: "RTX 3060".into(),
        ram: Ram { used: 21.6, total: 32.0 },
        cpu: Some(17.0),
        cpu_temp: Some((58, "MSI Afterburner")),
        models: Some(crate::sys::Models { vram: 10.4, ram: 13.2, cpu: Some(9.0) }),
        mem: Some(GpuMem { used: 11.4, shared: 5.6, qwen_dedicated: Some(10.4), qwen_shared: Some(5.5) }),
        spill: 0.0,
    };
    (sample, speed)
}

/// A ring for the pie form of a small bar: an arc from 12 o'clock, clockwise, on a 32 × 32 box (radius 13).
pub fn donut(f: f32) -> String {
    let f = f.clamp(0.0, 1.0) as f64;
    if f < 0.005 {
        return String::new();
    }
    if f > 0.995 {
        return "M 16 3 A 13 13 0 1 1 16 29 A 13 13 0 1 1 16 3".into();
    }
    let a = f * std::f64::consts::TAU;
    format!("M 16 3 A 13 13 0 {} 1 {:.2} {:.2}", (f > 0.5) as u8, 16.0 + 13.0 * a.sin(), 16.0 - 13.0 * a.cos())
}

/// Rough width of a label in Segoe UI at `px` (enough to line the bars up without a wide gap).
pub fn text_w(t: &str, px: f32) -> f32 {
    let em: f32 = t
        .chars()
        .map(|c| match c {
            ' ' => 0.27,
            'i' | 'l' | 'j' | 'I' | '.' | ',' => 0.26,
            'f' | 't' | 'r' => 0.36,
            'm' | 'w' => 0.78,
            'M' | 'W' => 0.86,
            c if c.is_ascii_digit() => 0.53,
            c if c.is_ascii_uppercase() => 0.64,
            _ => 0.52,
        })
        .sum();
    (em * px).ceil()
}

pub struct View {
    /// width of the small bars' label column at 11.5 px
    pub label_w: f32,
    /// what the mini widget shows besides the status
    pub mini: Vec<BarInfo>,
    pub main: Option<BarInfo>,
    pub bars: Vec<BarInfo>,
    pub tiles: Vec<TileInfo>,
    /// 0..1 for the pie icon per metric
    pub vram: Option<f32>,
    pub ram: Option<f32>,
    pub context: Option<f32>,
}

/// Build what the panel shows, in the order and forms chosen in Settings › Panel.
/// `loaded`: the model is in VRAM; `live`: the server answers.
/// A reading drawn both ways, with example values: as a bar and as a number (Settings › Panel's editor shows every
/// reading, on the panel or not).
pub fn both_ways(settings: &crate::config::Settings, key: &str) -> (BarInfo, TileInfo) {
    let (sample, speed) = example();
    let item = settings.items.iter().find(|i| i.key == key).cloned().unwrap_or_else(|| crate::config::PanelItem::new(key, false));
    let mut one = settings.clone();
    one.bar_style = "bars".into();
    one.items = vec![crate::config::PanelItem { bar: true, ..item.clone() }];
    let bar = build(&one, &sample, &speed, true, true).bars.into_iter().next().unwrap_or_default();
    one.items = vec![crate::config::PanelItem { bar: false, ..item }];
    let tile = build(&one, &sample, &speed, true, true).tiles.into_iter().next().unwrap_or_default();
    (bar, tile)
}

/// The models' part of a bar (as a share of the whole bar, like its fraction) and a line that says it. None for a
/// reading that isn't shared out between them and the rest.
fn models_part(key: &str, s: &Sample, fraction: f32) -> Option<(f32, String)> {
    let m = s.models.unwrap_or_default();
    let (part, total) = match key {
        "vram" => (m.vram, s.gpu.filter(|g| g.total > 0.0)?.total),
        "ram" => (m.ram, s.ram.total),
        "shared" => (s.mem?.qwen_shared.unwrap_or(0.0), (s.ram.total / 2.0).max(1.0)),
        "cpu" => (m.cpu.unwrap_or(0.0), 100.0),
        _ => return None,
    };
    let whole = fraction as f64 * total;
    let part = part.clamp(0.0, whole);
    let show = |v: f64| if key == "cpu" { format!("{v:.0}%") } else { format!("{} GB", gb(v)) };
    Some(((part / total.max(0.001)) as f32, format!("Blue: models, {}\nGrey: everything else, {}", show(part), show(whole - part))))
}

/// One item's reading, or the one chosen to stand in while it has nothing to show, with the key of what it is.
fn item_reading(settings: &crate::config::Settings, item: &crate::config::PanelItem, s: &Sample, speed: &Speed, loaded: bool, live: bool, pct: f64) -> (String, Reading) {
    let r = reading(&item.key, item.sub, s, speed, loaded, live, pct);
    if !r.known {
        if let Some(k) = settings.other_for(item) {
            // °F stays °F
            let sub = if crate::config::kind(&item.key).is_some_and(|i| i.sub == k.sub) { item.sub } else { k.sub_default };
            let mut o = reading(k.key, sub, s, speed, loaded, live, pct);
            if o.known {
                o.tip += &format!("\nHere while {} has nothing to show.", r.label);
                return (k.key.to_string(), o);
            }
        }
    }
    (item.key.clone(), r)
}

pub fn build(settings: &crate::config::Settings, s: &Sample, speed: &Speed, loaded: bool, live: bool) -> View {
    let pct = settings.memory_alert_pct as f64;
    let mut main = None;
    let mut bars = vec![];
    let mut tiles = vec![];
    for item in &settings.items {
        if !settings.shows(&item.key) {
            continue;
        }
        let (shown, r) = item_reading(settings, item, s, speed, loaded, live, pct);
        if item.bar {
            let part = models_part(&shown, s, r.fraction).filter(|_| settings.bar_split && r.known);
            let b = BarInfo {
                key: item.key.clone().into(),
                label: r.label.into(),
                cap_label: r.cap_label.into(),
                fraction: r.fraction,
                value: r.value.into(),
                total: r.total.into(),
                short: r.short.into(),
                level: r.level,
                known: r.known,
                tip: match &part { Some((_, t)) => format!("{t}\n\n{}", r.tip), None => r.tip }.into(),
                arc: donut(if r.known { r.fraction } else { 0.0 }).into(),
                split: part.is_some(),
                part: part.as_ref().map_or(0.0, |p| p.0),
                part_arc: donut(part.as_ref().map_or(0.0, |p| p.0)).into(),
                flag: if shown == "vram" { spill_flag(s.spill) } else { 0 },
                fill: true,
            };
            if settings.bar_style == "main" && main.is_none() {
                main = Some(b);
            } else if bars.len() < crate::config::MAX_SMALL_BARS {
                bars.push(b);
            }
        } else if tiles.len() < crate::config::MAX_NUMBERS {
            tiles.push(TileInfo { flag: if shown == "vram" { spill_flag(s.spill) } else { 0 }, key: item.key.clone().into(), label: r.label.into(), value: r.number.into(), level: r.level, known: r.known, tip: r.tip.into(), spark: r.spark.into() });
        }
    }
    let frac = |key: &str| {
        let r = reading(key, false, s, speed, loaded, live, pct);
        r.known.then_some(r.fraction)
    };
    let label_w = bars.iter().map(|b| text_w(&b.cap_label, 11.5) + if b.flag > 0 { 12.0 } else { 0.0 }).fold(0.0, f32::max);
    let mini = settings
        .mini_stats
        .iter()
        .filter(|k| k.as_str() != "status" && settings.shows(k))
        .map(|k| {
            // the stand-in chosen for it on the panel holds here too
            let item = settings.items.iter().find(|i| &i.key == k);
            let item = crate::config::PanelItem { sub: false, ..item.cloned().unwrap_or_else(|| crate::config::PanelItem::new(k, false)) };
            let (k, r) = item_reading(settings, &item, s, speed, loaded, live, pct);
            let label = match k.as_str() {
                "last" => "Last".to_string(),
                "temp" => "GPU".to_string(),
                "hotspot" => "Hotspot".to_string(),
                "perf" => "Perf".to_string(),
                "cpu" | "cputemp" => "CPU".to_string(),
                _ => r.label,
            };
            let fill = crate::config::kind(&k).is_some_and(|k| k.can_bar);
            let part = models_part(&k, s, r.fraction).filter(|_| settings.bar_split && r.known && settings.mini_form != "text");
            BarInfo {
                key: k.as_str().into(),
                label: label.into(),
                cap_label: "".into(),
                value: r.short.clone().into(),
                total: "".into(),
                short: r.short.into(),
                fraction: if r.known { r.fraction } else { 0.0 },
                level: r.level,
                known: r.known,
                tip: match &part { Some((_, t)) => format!("{t}\n\n{}", r.tip), None => r.tip }.into(),
                split: part.is_some(),
                part: part.as_ref().map_or(0.0, |p| p.0),
                part_arc: donut(part.as_ref().map_or(0.0, |p| p.0)).into(),
                arc: if fill { donut(if r.known { r.fraction } else { 0.0 }).into() } else { "".into() },
                flag: if k == "vram" { spill_flag(s.spill) } else { 0 },
                fill,
            }
        })
        .collect();
    View { label_w, mini, main, bars, tiles, vram: frac("vram"), ram: frac("ram"), context: frac("context") }
}

/// A voice or image model's own numbers, for its tab in the panel. All of it is already known without asking the
/// model: memory and uptime from Windows, use from the gateway's own count of the requests it passed on.
#[derive(Clone, Debug, Default)]
pub struct ModelUse {
    pub vram: Option<f64>,
    pub ram: Option<f64>,
    pub uptime_s: Option<f64>,
    pub requests: u64,
    pub inflight: usize,
    pub last_ago_s: Option<f64>,
    pub last_ms: Option<u64>,
    pub busy: bool,
    pub port: u16,
}

/// Tabs that fit (`max`) and the rest for a dropdown, in order; a selected tab from the rest takes the last place.
pub fn split_tabs<T: Clone>(all: Vec<T>, key: impl Fn(&T) -> String, selected: &str, max: usize) -> (Vec<T>, Vec<T>) {
    if all.len() <= max || max == 0 {
        return (all, vec![]);
    }
    let mut shown: Vec<T> = all[..max].to_vec();
    if let Some(i) = all.iter().position(|t| key(t) == selected).filter(|i| *i >= max) {
        shown[max - 1] = all[i].clone();
    }
    let more = all.into_iter().filter(|t| !shown.iter().any(|s| key(s) == key(t))).collect();
    (shown, more)
}

fn fmt_took(ms: u64) -> String {
    if ms < 1000 { format!("{ms} ms") } else if ms < 60_000 { format!("{:.1} s", ms as f64 / 1000.0) } else { format!("{}m {:02}s", ms / 60_000, ms / 1000 % 60) }
}

/// The panel's view for a voice or image model: its VRAM and RAM as bars (big bar or small ones, as Settings › Panel
/// has it), then six numbers.
pub fn model_view(settings: &crate::config::Settings, s: &Sample, u: &ModelUse) -> View {
    let pct = settings.memory_alert_pct as f64 / 100.0;
    let bar = |key: &str, label: &str, used: Option<f64>, total: f64, tip: &str| {
        let f = match used {
            Some(v) if total > 0.0 => (v / total).clamp(0.0, 1.0) as f32,
            _ => 0.0,
        };
        let level = if (f as f64) >= pct { 2 } else if (f as f64) >= pct - 0.1 { 1 } else { 0 };
        let total_s = if total > 0.0 { format!(" / {} GB", gb(total)) } else { String::new() };
        BarInfo {
            key: key.into(),
            label: label.into(),
            cap_label: label.into(),
            value: used.map(gb).unwrap_or_else(|| "—".into()).into(),
            total: total_s.into(),
            short: used.map(|v| format!("{} GB", gb(v))).unwrap_or_else(|| "—".into()).into(),
            fraction: f,
            level,
            known: used.is_some(),
            tip: tip.into(),
            arc: donut(f).into(),
            flag: 0,
            fill: true,
            ..Default::default()
        }
    };
    let vram = bar("vram", "VRAM", u.vram, s.gpu.map(|g| g.total).unwrap_or(0.0), "This model's own share of the graphics card's memory");
    let ram = bar("ram", "RAM", u.ram, s.ram.total, "This model's own memory (private bytes) out of the PC's RAM");
    let (main, bars) = if settings.bar_style == "main" { (Some(vram), vec![ram]) } else { (None, vec![vram, ram]) };
    let tile = |key: &str, label: &str, value: Option<String>, level: i32, tip: &str| TileInfo {
        key: key.into(),
        label: label.into(),
        known: value.is_some(),
        value: value.unwrap_or_else(|| "—".into()).into(),
        level,
        tip: tip.into(),
        spark: "".into(),
        flag: 0,
    };
    let working = u.busy || u.inflight > 0;
    let tiles = vec![
        tile("status", "Status", Some(if working { "Working".into() } else { "Idle".into() }), 0, "Answering a request now, or waiting for the next one"),
        tile("requests", "Requests", Some(u.requests.to_string()), 0, "Requests that came through the gateway since the tray started (apps that call the model's own port aren't counted)"),
        tile("last", "Last request", u.last_ago_s.map(fmt_ago), 0, "When the gateway last passed it a request"),
        tile("took", "Last took", u.last_ms.map(fmt_took), 0, "How long the last request took, loading included when it had to load first"),
        tile("port", "Port", (u.port > 0).then(|| u.port.to_string()), 0, "Where its own server listens, on this PC only"),
        tile("uptime", "Uptime", u.uptime_s.map(fmt_uptime), 0, "How long its server has been running"),
    ];
    let label_w = bars.iter().map(|b| text_w(&b.cap_label, 11.5)).fold(0.0, f32::max);
    View { label_w, mini: vec![], main, bars, tiles, vram: None, ram: None, context: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strata::Req;

    fn req(id: &str, tok_s: f64, hit: f64, file_mb: f64, ctx: u64) -> Req {
        Req { id: id.into(), decode_tok_s: Some(tok_s), hit_rate: Some(hit), file_mb: Some(file_mb), context: ctx, output_tokens: 200, time: 0.0, duration_s: 5.0 }
    }

    /// Feed requests one poll at a time (Strata lists them newest first); returns the last verdicts.
    fn feed(speed: &mut Speed, all: &mut Vec<Req>, r: Req) -> Vec<Verdict> {
        all.insert(0, r);
        let m = Metrics { requests: all.clone(), ..Default::default() };
        speed.update(&m).into_iter().map(|(_, v)| v).collect()
    }

    #[test]
    fn extra_tabs_go_to_the_dropdown() {
        let all: Vec<String> = ["", "breeze", "drama-3", "comfyui"].iter().map(|s| s.to_string()).collect();
        let k = |s: &String| s.clone();
        let (shown, more) = split_tabs(all.clone(), k, "", 3);
        assert_eq!((shown, more), (vec!["".to_string(), "breeze".into(), "drama-3".into()], vec!["comfyui".to_string()]));
        // picked from the dropdown: it takes the last place, the one it replaced goes to the dropdown
        let (shown, more) = split_tabs(all.clone(), k, "comfyui", 3);
        assert_eq!((shown, more), (vec!["".to_string(), "breeze".into(), "comfyui".into()], vec!["drama-3".to_string()]));
        let (shown, more) = split_tabs(all[..2].to_vec(), k, "", 3);
        assert_eq!((shown.len(), more.len()), (2, 0));
    }

    #[test]
    fn a_model_tab_shows_its_own_use() {
        let settings = crate::config::Settings::default();
        let s = Sample { gpu: Some(Gpu { used: 9.0, total: 12.0, ..Default::default() }), ram: Ram { used: 16.0, total: 32.0 }, ..Default::default() };
        let u = ModelUse { vram: Some(8.9), ram: Some(2.1), uptime_s: Some(3700.0), requests: 3, last_ago_s: Some(90.0), last_ms: Some(37_800), port: 8188, ..Default::default() };
        let v = model_view(&settings, &s, &u);
        let all: Vec<String> = v.main.iter().chain(v.bars.iter()).map(|b| format!("{} {}{}", b.label, b.value, b.total)).collect();
        assert!(all.contains(&"VRAM 8.9 / 12.0 GB".to_string()), "{all:?}");
        let tiles: Vec<(String, String)> = v.tiles.iter().map(|t| (t.label.to_string(), t.value.to_string())).collect();
        assert_eq!(tiles.len(), 6);
        assert!(tiles.contains(&("Last took".into(), "37.8 s".into())), "{tiles:?}");
        assert!(tiles.contains(&("Requests".into(), "3".into())));
        assert!(tiles.contains(&("Status".into(), "Idle".into())));
        // nothing known yet: dashes, not zeros
        let v = model_view(&settings, &s, &ModelUse::default());
        assert!(v.tiles.iter().any(|t| t.label == "Last took" && t.value == "—" && !t.known));
    }

    #[test]
    fn judges_speed_against_recent_answers() {
        let mut s = Speed::new();
        let mut all = vec![];
        // the first poll only seeds the history: no verdicts for what happened before the tray looked
        feed(&mut s, &mut all, req("a", 40.0, 0.93, 0.0, 3000));
        for (i, t) in [42.0, 41.0, 39.0, 43.0].iter().enumerate() {
            assert_eq!(feed(&mut s, &mut all, req(&format!("b{i}"), *t, 0.92, 0.0, 3000)), vec![Verdict::Normal]);
        }
        assert_eq!(feed(&mut s, &mut all, req("disk", 12.0, 0.9, 900.0, 3000)), vec![Verdict::Disk]);
        assert_eq!(feed(&mut s, &mut all, req("cache", 18.0, 0.60, 0.0, 3000)), vec![Verdict::CacheMissing]);
        assert_eq!(feed(&mut s, &mut all, req("long", 20.0, 0.92, 0.0, 40000)), vec![Verdict::LongContext]);
        assert_eq!(feed(&mut s, &mut all, req("slow", 15.0, 0.92, 0.0, 3000)), vec![Verdict::Slow]);
        assert_eq!(feed(&mut s, &mut all, req("ok", 38.0, 0.92, 0.0, 3000)), vec![Verdict::Normal]);
        assert!(s.spark().starts_with("M "));
    }

    #[test]
    fn gpu_hotspot_is_an_optional_live_reading() {
        use crate::config::{PanelItem, Settings};
        let mut settings = Settings::default();
        settings.set_ext("hotspot", true);
        settings.items = vec![PanelItem::new("hotspot", false)];
        settings.mini_stats = vec!["hotspot".into()];
        let mut sample = Sample { gpu: Some(Gpu { hotspot: Some(84), ..Default::default() }), gpu_name: "RTX 3060".into(), ..Default::default() };
        let speed = Speed::new();
        let v = build(&settings, &sample, &speed, false, false);
        assert_eq!(v.tiles.len(), 1);
        assert_eq!(v.tiles[0].label, "GPU hotspot");
        assert_eq!(v.tiles[0].value, "84°C");
        assert!(v.tiles[0].known);
        assert_eq!(v.mini.len(), 1);
        assert_eq!(v.mini[0].label, "Hotspot");
        assert_eq!(v.mini[0].value, "84°C");
        // the item's own option: Fahrenheit
        settings.items[0].sub = true;
        let v = build(&settings, &sample, &speed, false, false);
        assert_eq!(v.tiles[0].value, "183°F");
        // off: the module's item and widget reading stay hidden
        settings.set_ext("hotspot", false);
        let v = build(&settings, &sample, &speed, false, false);
        assert!(v.tiles.is_empty());
        assert!(v.mini.is_empty());
        // on but no reading from the driver: shown as unknown, not a made-up zero
        settings.set_ext("hotspot", true);
        sample.gpu.as_mut().unwrap().hotspot = None;
        let v = build(&settings, &sample, &speed, false, false);
        assert!(!v.tiles[0].known);
        assert_eq!(v.tiles[0].value, "—");
    }

    #[test]
    fn memory_warnings_fire_once_until_it_drops() {
        let mut w = MemoryWatch::new();
        let mut s = Sample { ram: Ram { used: 30.0, total: 32.0 }, ..Default::default() };
        assert_eq!(w.check(&s, true, 90).len(), 1);
        assert_eq!(w.check(&s, true, 90).len(), 0);
        s.ram.used = 26.0; // 81%: below 90 - 5, re-armed
        assert_eq!(w.check(&s, true, 90).len(), 0);
        s.ram.used = 30.0;
        assert_eq!(w.check(&s, true, 90).len(), 1);
        // VRAM full of Qwen's own cache is it doing its job: no warning; other apps filling it is
        let mut g = Sample { gpu: Some(Gpu { used: 11.8, total: 12.0, temp: None, hotspot: None, util: None }), ..Default::default() };
        g.mem = Some(GpuMem { used: 11.8, shared: 5.6, qwen_dedicated: Some(10.4), qwen_shared: Some(5.5) });
        assert_eq!(w.check(&g, true, 90).len(), 0);
        g.mem = None;
        assert_eq!(w.check(&g, false, 90).len(), 1);
    }
}

#[cfg(test)]
mod more_tests {
    use super::*;

    #[test]
    fn spill_counts_growth_after_loading_settles() {
        let mut w = SpillWatch::new();
        let mut s = Sample { mem: Some(GpuMem { used: 11.6, shared: 5.6, qwen_dedicated: Some(10.0), qwen_shared: Some(5.5) }), ..Default::default() };
        assert_eq!(w.update(&s, false), 0.0);
        w.loaded_at = Some(Instant::now() - Duration::from_secs(30));
        assert_eq!(w.update(&s, true), 0.0); // the expert pool is the baseline, not spill
        s.mem.as_mut().unwrap().qwen_shared = Some(7.0);
        assert!((w.update(&s, true) - 1.5).abs() < 1e-9);
        assert_eq!(w.update(&s, false), 0.0); // unloading resets it
    }

    #[test]
    fn donut_paths() {
        assert_eq!(donut(0.0), "");
        assert!(donut(0.25).starts_with("M 16 3 A 13 13 0 0 1 29.00 16.00"));
        assert!(donut(0.75).contains(" 0 1 1 "));
        assert!(text_w("RAM (32 GB)", 11.5) > text_w("RAM", 11.5));
    }

    #[test]
    fn the_speed_tip_has_a_line_for_each_thing() {
        let (s, mut speed) = example();
        speed.tested = Some(42.0);
        speed.baseline = Some(43.0);
        let read = |speed: &Speed, key: &str, sub: bool| reading(key, sub, &s, speed, true, true, 90.0);
        assert_eq!(read(&speed, "speed", true).tip, "Last answer: 42 tok/s (avg 43 tok/s)\nPerformance: 100% (benchmark: 42 tok/s)");
        let p = read(&speed, "perf", false);
        assert_eq!((p.number.as_str(), p.level, p.fraction), ("100%", 0, 1.0));
        assert_eq!(read(&speed, "perf", true).number, "42/42 tok/s");
        // slowed down by a long context
        speed.tested = Some(84.0);
        speed.points.back_mut().unwrap().ctx = 48_000;
        let p = read(&speed, "perf", false);
        assert_eq!((p.number.as_str(), p.level), ("50%", 1));
        assert!(p.tip.ends_with("\nLikely cause: a long context (47K tokens in use)"), "{}", p.tip);
        assert_eq!(read(&speed, "speed", true).label, "Speed · 50%");
        speed.tested = None;
        assert!(!read(&speed, "perf", false).known && !read(&speed, "speed", false).tip.contains('%'));
    }

    #[test]
    fn speed_falls_back_to_what_is_known() {
        let (s, mut speed) = example();
        let off = Sample { metrics: None, ..s.clone() };
        let read = |speed: &Speed, loaded: bool| reading("speed", true, &off, speed, loaded, false, 90.0);
        // unloaded after answering: its last answer, called that
        let r = read(&speed, false);
        assert_eq!((r.label.as_str(), r.number.as_str(), r.known), ("Last speed", "42 tok/s", true));
        assert_eq!(read(&speed, true).label, "Speed");
        // the tray just started: from an earlier run, else the benchmark, else nothing
        speed = Speed::new();
        assert!(!read(&speed, false).known);
        speed.tested = Some(63.0);
        assert_eq!((read(&speed, false).label.as_str(), read(&speed, false).number.as_str()), ("Benchmark", "63 tok/s"));
        speed.remembered = Some(51.4);
        assert_eq!((read(&speed, false).label.as_str(), read(&speed, false).number.as_str()), ("Last speed", "51 tok/s"));
    }

    #[test]
    fn bars_can_tell_the_models_part_apart() {
        use crate::config::{PanelItem, Settings};
        let (mut s, speed) = example();
        let mut st = Settings { bar_style: "bars".into(), items: ["vram", "ram", "cpu"].iter().map(|k| PanelItem::new(k, true)).collect(), ..Default::default() };
        assert!(build(&st, &s, &speed, true, true).bars.iter().all(|b| !b.split && !b.tip.contains("Grey")), "off unless turned on");
        st.bar_split = true;
        let v = build(&st, &s, &speed, true, true).bars;
        assert!((v[0].part - 10.4 / 12.0).abs() < 0.001 && v[0].part < v[0].fraction);
        assert!(v[0].tip.starts_with("Blue: models, 10.4 GB\nGrey: everything else, 1.0 GB\n"), "{}", v[0].tip);
        assert!(v[2].tip.starts_with("Blue: models, 9%\nGrey: everything else, 8%\n"), "{}", v[2].tip);
        // two readings taken a moment apart: never more than the bar itself
        s.models = Some(crate::sys::Models { vram: 11.9, ram: 40.0, cpu: Some(30.0) });
        assert!(build(&st, &s, &speed, true, true).bars.iter().all(|b| b.part <= b.fraction + 0.001));
        // nothing running: all of it is the rest's
        s.models = None;
        assert!(build(&st, &s, &speed, false, false).bars.iter().all(|b| b.split && b.part == 0.0));
        // a reading that isn't shared out stays one colour
        st.items = vec![PanelItem::new("context", true)];
        assert!(!build(&st, &s, &speed, true, true).bars[0].split);
    }

    #[test]
    fn a_reading_without_data_shows_its_stand_in() {
        use crate::config::{PanelItem, Settings};
        let (full, answered) = example();
        let none = Speed::new();
        let mut st = Settings { items: vec![PanelItem { other: "cputemp".into(), ..PanelItem::new("cache", false) }], ..Default::default() };
        let tile = |st: &Settings, s: &Sample, sp: &Speed| build(st, s, sp, true, true).tiles[0].clone();
        assert_eq!(tile(&st, &full, &answered).label, "Expert cache", "it has data of its own");
        let t = tile(&st, &full, &none);
        assert_eq!((t.label.as_str(), t.value.as_str(), t.key.as_str()), ("CPU temp", "58°C", "cache"));
        // the stand-in has nothing either: the item's own dash
        let cold = Sample { cpu_temp: None, ..full.clone() };
        assert_eq!((tile(&st, &cold, &none).label.as_str(), tile(&st, &cold, &none).known), ("Expert cache", false));
        // the widget follows
        st.mini_stats = vec!["cache".into()];
        assert_eq!(build(&st, &full, &none, true, true).mini[0].label, "CPU");
        // on the panel already: not twice
        st.items.push(PanelItem::new("cputemp", false));
        assert_eq!(tile(&st, &full, &none).label, "Expert cache");
        // a bar takes only what can be a bar
        st.items = vec![PanelItem { other: "cputemp".into(), ..PanelItem::new("cache", true) }];
        assert!(st.other_for(&st.items[0]).is_none());
        st.items[0].other = "cpu".into();
        st.bar_style = "bars".into();
        assert_eq!(build(&st, &full, &none, true, true).bars[0].label, "CPU load");
        // °F stays °F, and an older settings file has no such choice
        st.items = vec![PanelItem { sub: true, other: "cputemp".into(), ..PanelItem::new("temp", false) }];
        let off = Sample { gpu: None, ..full.clone() };
        assert_eq!(tile(&st, &off, &none).value, "136°F");
        let old: PanelItem = serde_json::from_str(r#"{"key":"cache","bar":false,"sub":false}"#).unwrap();
        assert_eq!(old, PanelItem::new("cache", false));
    }
}
