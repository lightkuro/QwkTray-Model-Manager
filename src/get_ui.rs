//! The Installs page (Settings › Installs): its rows, the one download that can run, and setting the model up once it's here.

use super::*;
use crate::get::{self, Flavour, Plan};
use crate::net::{self, Ctl, STOPPED};

pub struct Get {
    list: Rc<VecModel<GetRow>>,
    big: Rc<VecModel<GetRow>>,
    found: Rc<VecModel<GetRow>>,
    /// what the last link offered
    plans: Vec<Plan>,
    looking: bool,
    error: String,
    /// the error is that Microsoft's runtime is missing: offer its page
    runtime: bool,
    active: Option<Active>,
    /// the last one that came in
    ready: String,
    /// this PC: the card's full name, its memory, its driver; and all RAM (GiB)
    card: (String, f64, String),
    ram: f64,
    free: String,
}

struct Active {
    key: String,
    label: String,
    total: u64,
    ctl: Arc<Ctl>,
    pace: get::Pace,
    ended: Arc<AtomicBool>,
}

impl Get {
    pub fn new(b: &Bridge) -> Self {
        let g = Get {
            list: Rc::default(),
            big: Rc::default(),
            found: Rc::default(),
            plans: vec![],
            looking: false,
            error: String::new(),
            runtime: false,
            active: None,
            ready: String::new(),
            card: sys::gpu_card().unwrap_or_default(),
            ram: sys::ram().total,
            free: String::new(),
        };
        b.set_get_list(ModelRc::from(g.list.clone()));
        b.set_get_big(ModelRc::from(g.big.clone()));
        b.set_get_found(ModelRc::from(g.found.clone()));
        g
    }
}

/// A download's model is one of the tray's already.
fn is_here(s: &Settings, p: &Plan) -> bool {
    let Some(f) = p.files.first() else { return false };
    s.llama_models.iter().any(|m| m.gguf.file_name().is_some_and(|n| n.to_string_lossy() == f.name.as_str()))
}

fn has_llama(a: &App) -> bool {
    files::is_file(&llama::server_exe(&a.settings.llama_dir))
}

/// llama.cpp's build for this PC, when it isn't here yet.
fn engine(a: &App) -> Option<Flavour> {
    (!has_llama(a)).then(|| Flavour::for_card(&a.get.card.0, &a.get.card.2))
}

fn row(s: &Settings, (vram, ram): (f64, f64), p: &Plan, best: bool) -> GetRow {
    let (f, no_eyes) = get::fit(p, vram, ram);
    // one that was started keeps the files it was started with
    let started = s.get_unfinished.iter().find(|u| u.key == p.key);
    let bytes = match started {
        Some(u) => u.bytes(),
        None => p.bytes() - p.mmproj.as_ref().filter(|_| no_eyes).map(|m| m.size).unwrap_or(0),
    };
    let mut r = GetRow {
        key: p.key.as_str().into(),
        name: p.label.as_str().into(),
        what: p.what.as_str().into(),
        size: get::size_text(bytes).into(),
        source: format!("{} · license: {}", p.repo, p.license).into(),
        fit: f.1.into(),
        level: f.0,
        best,
        state: if is_here(s, p) { 3 } else if started.is_some() { 2 } else { 0 },
        frac: 0.0,
        line: "".into(),
    };
    if let (2, Some(u)) = (r.state, started) {
        let dir = u.dir(&s.models_dir);
        let have: u64 = u.all().map(|f| files::len(&dir.join(&f.name)).or_else(|| files::len(&net::part(&dir.join(&f.name)))).unwrap_or(0)).sum();
        r.frac = have as f32 / u.bytes().max(1) as f32;
        r.line = format!("Stopped at {:.0}%", r.frac * 100.0).into();
    }
    r
}

fn big_rows(presets: &[Preset], (vram, ram): (f64, f64)) -> Vec<GetRow> {
    get::BIG
        .iter()
        .map(|b| {
            let f = b.fit(vram, ram);
            GetRow {
                key: b.key.into(),
                name: b.label.into(),
                what: b.what.into(),
                size: get::size_text(b.bytes()).into(),
                source: format!("{} · license: Apache-2.0", b.repo).into(),
                fit: f.1.into(),
                level: f.0,
                best: false,
                state: if presets.iter().any(|p| p.name == b.key) { 3 } else { 0 },
                frac: 0.0,
                line: "".into(),
            }
        })
        .collect()
}

/// The page for the offscreen pictures: a PC with 12 GB and 32 GB of RAM.
#[cfg(feature = "snapshot")]
pub fn example(b: &Bridge, what: &str) {
    let mut s = Settings::default();
    let (pc, picks) = ((12.0, 31.9), get::picks());
    if what == "busy" {
        s.get_unfinished = vec![picks[0].clone()];
        s.llama_models = vec![config::LlamaModel { gguf: picks[1].files[0].name.clone().into(), ..Default::default() }];
    }
    let best = get::best(&picks, pc.0, pc.1);
    let mut list: Vec<GetRow> = picks.iter().map(|p| row(&s, pc, p, best.as_ref() == Some(&p.key))).collect();
    if what == "busy" {
        (list[3].state, list[3].frac, list[3].line) = (1, 0.38, "2.8 of 7.3 GB · 3.1 MB/s · about 24 min left".into());
    }
    let link = Plan { key: "Some-Model-24B-Instruct-UD-Q4_K_XL".into(), label: "Some-Model-24B-Instruct-UD-Q4_K_XL".into(), what: "".into(), repo: "someone/Some-Model-24B-Instruct-GGUF".into(), ..picks[4].clone() };
    let found = if what == "busy" { vec![row(&s, pc, &link, false), row(&s, pc, &Plan { moe: false, ..link.clone() }, false)] } else { vec![] };
    b.set_get_list(ModelRc::new(VecModel::from(list)));
    b.set_get_found(ModelRc::new(VecModel::from(found)));
    b.set_get_big(ModelRc::new(VecModel::from(big_rows(&[], pc))));
    b.set_get_busy(if what == "busy" { "Gemma 4 12B".into() } else { "".into() });
    b.set_get_error(if what == "error" { "llama.cpp needs Microsoft's Visual C++ runtime, which isn't on this PC yet. Install it from Microsoft, then click Get again.".into() } else { "".into() });
    b.set_get_runtime(what == "error");
    b.set_get_ready(if what == "busy" { "Qwen3.5 4B".into() } else { "".into() });
    b.set_get_engine(if what == "first" { get::size_text(Flavour::Cuda.bytes()).into() } else { "".into() });
    b.set_get_pc("This PC: NVIDIA GeForce RTX 3060 with 12 GB, 32 GB of RAM".into());
    b.set_get_dir(r"C:\Users\you\QwkTray\Models".into());
    b.set_get_free("226 GB free".into());
}

/// Put the page's state on the bridge. No files are read here on the window's thread (see files.rs).
pub fn fill(a: &mut App) {
    let picks = get::picks();
    let (s, pc) = (&a.settings, (a.get.card.1, a.get.ram));
    let best = get::best(&picks, pc.0, pc.1);
    let mut list: Vec<GetRow> = picks.iter().map(|p| row(s, pc, p, best.as_ref() == Some(&p.key))).collect();
    // unfinished ones from a link, which may be gone from the page since
    let odd = s.get_unfinished.iter().filter(|u| !picks.iter().any(|p| p.key == u.key) && !a.get.plans.iter().any(|p| p.key == u.key));
    list.extend(odd.map(|u| row(s, pc, u, false)));
    let mut found: Vec<GetRow> = a.get.plans.iter().map(|p| row(s, pc, p, false)).collect();
    let mut big = big_rows(&a.presets, pc);
    let mut busy = "".to_string();
    if let Some(x) = a.get.active.as_mut() {
        let done = x.ctl.done.load(Ordering::Relaxed);
        let note = x.ctl.said();
        let line = if x.ctl.stopped() { "Stopping…".to_string() } else if note.is_empty() { x.pace.text(done, x.total) } else { note };
        for r in list.iter_mut().chain(found.iter_mut()).chain(big.iter_mut()).filter(|r| r.key == x.key.as_str()) {
            r.state = 1;
            r.frac = done as f32 / x.total.max(1) as f32;
            r.line = line.as_str().into();
        }
        busy = x.label.clone();
    }
    sync(&a.get.list, list);
    sync(&a.get.big, big);
    sync(&a.get.found, found);
    let b = a.ui.global::<Bridge>();
    b.set_get_busy(busy.into());
    b.set_get_looking(a.get.looking);
    b.set_get_error(a.get.error.as_str().into());
    b.set_get_runtime(a.get.runtime);
    b.set_get_ready(a.get.ready.as_str().into());
    b.set_get_dir(a.settings.models_dir.display().to_string().into());
    b.set_get_free(a.get.free.as_str().into());
    b.set_get_engine(engine(a).map(|f| get::size_text(f.bytes())).unwrap_or_default().into());
    let card = if a.get.card.1 >= 1.0 { format!("{} with {:.0} GB", a.get.card.0, a.get.card.1) } else { "no graphics card with its own memory".into() };
    b.set_get_pc(format!("This PC: {card}, {:.0} GB of RAM", a.get.ram).into());
}

/// Show it at once, without a whole refresh.
fn show(a: &mut App) {
    if a.full.is_none() {
        return;
    }
    fill(a);
    if let Some(w) = &a.full {
        mirror(&a.ui.global::<Bridge>(), &w.global::<Bridge>());
    }
}

pub fn open(a: &mut App) {
    free_space(a);
    open_full(a, Some("get"));
}

fn free_space(a: &App) {
    let dir = a.settings.models_dir.clone();
    std::thread::spawn(move || {
        let t = net::disk_free(&dir).map(|f| format!("{} free", get::size_text(f))).unwrap_or_default();
        later(move |a| {
            a.get.free = t;
            show(a);
        });
    });
}

pub fn act(a: &mut App, what: &str, value: &str) {
    match what {
        "start" => {
            a.get.error.clear();
            a.get.runtime = false;
            a.get.ready.clear();
            start(a, value);
        }
        "stop" => {
            if let Some(x) = &a.get.active {
                log(&format!("get: stopping {}", x.key));
                x.ctl.stop.store(true, Ordering::Relaxed);
            }
        }
        "forget" if a.get.active.is_none() => {
            if let Some(i) = a.settings.get_unfinished.iter().position(|p| p.key == value) {
                let p = a.settings.get_unfinished.remove(i);
                get::forget(&p, &a.settings.models_dir);
                files::forget();
                log(&format!("get: the unfinished download of {} was deleted", p.key));
                a.settings.save(&a.paths.settings);
                free_space(a);
            }
        }
        "look" if !a.get.looking => {
            a.get.looking = true;
            a.get.error.clear();
            a.get.runtime = false;
            a.get.plans.clear();
            let text = value.to_string();
            std::thread::spawn(move || {
                let r = get::look(&text);
                later(move |a| {
                    a.get.looking = false;
                    match r {
                        Ok(l) => a.get.plans = l,
                        Err(e) => a.get.error = e,
                    }
                    show(a);
                });
            });
        }
        // a started download stays where it is, so not while there is one
        "dir" if a.get.active.is_none() && a.settings.get_unfinished.is_empty() => pick(a, |w| win::pick_folder(w, "Where downloaded models go"), |a, dir| {
            a.settings.models_dir = dir;
            a.settings.save(&a.paths.settings);
            free_space(a);
            refresh(a);
        }),
        "open" => {
            // (made by the first download otherwise)
            let dir = a.settings.models_dir.clone();
            match std::fs::create_dir_all(&dir) {
                Ok(()) => win::shell_open_path(&dir),
                Err(e) => toast(a, &format!("Couldn't open {}: {e}", dir.display())),
            }
        }
        "dir" => toast(a, "Finish or delete the unfinished download first"),
        "runtime" => win::shell_open(get::RUNTIME_URL),
        _ => {}
    }
    show(a);
}

fn start(a: &mut App, key: &str) {
    if a.get.active.is_some() {
        return;
    }
    if let Some(b) = get::BIG.iter().find(|b| b.key == key) {
        return start_big(a, b);
    }
    let started = a.settings.get_unfinished.iter().find(|p| p.key == key).cloned();
    let plan = started.or_else(|| {
        let mut p = get::picks().into_iter().chain(a.get.plans.iter().cloned()).find(|p| p.key == key)?;
        if get::fit(&p, a.get.card.1, a.get.ram).1 {
            p.mmproj = None; // it would push the model off the card
        }
        Some(p)
    });
    let Some(plan) = plan.filter(|p| !is_here(&a.settings, p)) else { return };
    let engine = engine(a);
    if engine.is_some() && !get::has_runtime() {
        a.get.error = "llama.cpp needs Microsoft's Visual C++ runtime, which isn't on this PC yet. Install it from Microsoft, then click Get again.".into();
        a.get.runtime = true;
        return;
    }
    log(&format!("get: {} ({}, from {}){}", plan.key, get::size_text(plan.bytes()), plan.repo, engine.map(|f| format!(" with llama.cpp {} {f:?}", get::BUILD)).unwrap_or_default()));
    if !a.settings.get_unfinished.iter().any(|p| p.key == plan.key) {
        a.settings.get_unfinished.push(plan.clone());
        a.settings.save(&a.paths.settings);
    }
    let total = plan.bytes() + engine.map(Flavour::bytes).unwrap_or(0);
    let models = a.settings.models_dir.clone();
    let label = plan.label.clone();
    run(a, key, &label, total, move |ctl| get::get_model(&plan, &models, engine, ctl).map(|dir| (plan, dir)), |a, r| match r {
        Ok((plan, dir)) => arrived(a, plan, dir),
        Err(e) => failed(a, e),
    });
}

/// Run `work` on a thread, with the page following it, then `done` on the window's.
fn run<T: Send + 'static>(a: &mut App, key: &str, label: &str, total: u64, work: impl FnOnce(&Ctl) -> Result<T, String> + Send + 'static,
                          done: impl FnOnce(&mut App, Result<T, String>) + Send + 'static) {
    let (ctl, ended) = (Arc::new(Ctl::default()), Arc::new(AtomicBool::new(false)));
    a.get.active = Some(Active { key: key.into(), label: label.into(), total, ctl: ctl.clone(), pace: Default::default(), ended: ended.clone() });
    let over = ended.clone();
    std::thread::spawn(move || {
        while !over.load(Ordering::Relaxed) {
            later(show);
            std::thread::sleep(Duration::from_millis(700));
        }
    });
    std::thread::spawn(move || {
        let r = work(&ctl);
        ended.store(true, Ordering::Relaxed);
        later(move |a| {
            a.get.active = None;
            files::forget();
            done(a, r);
            free_space(a);
            refresh(a);
        });
    });
}

fn failed(a: &mut App, e: String) {
    log(&format!("get: {e}"));
    if e != STOPPED {
        a.get.runtime = e.contains("Visual C++");
        let mut c = e.chars();
        a.get.error = c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default();
        notify(a, "The model wasn't set up", &a.get.error);
    }
}

/// Everything is here: add it as a llama.cpp model with settings that suit this PC, and start it.
fn arrived(a: &mut App, plan: Plan, engine: Option<PathBuf>) {
    if let Some(d) = engine {
        log(&format!("llama.cpp is in {}", d.display()));
        a.settings.llama_dir = d;
    }
    a.settings.set_ext("llama", true);
    a.settings.get_unfinished.retain(|p| p.key != plan.key);
    let dir = plan.dir(&a.settings.models_dir);
    let name = add_llama_model(&mut a.settings, dir.join(&plan.files[0].name));
    let id = format!("{LLAMA_PREFIX}{name}");
    a.settings.model_names.insert(id.clone(), plan.label.chars().take(60).collect());
    if let Some(i) = a.settings.llama_models.iter().position(|m| m.name == name) {
        let m = suit(&plan, &dir, a.settings.llama_models[i].clone(), (a.get.card.1, a.get.ram), |m| moe_suggest(a, m),
                     |m| gguf::layout_cached(&m.gguf).map(|l| l.layers));
        log(&format!("get: {name} is set up: {:?}", llama::args(&m)));
        a.settings.llama_models[i] = m;
    }
    in_use(a, &id, &plan.label, false);
}

/// A model's settings for this PC: its pictures file, and what goes where when the card can't hold it all.
fn suit(plan: &Plan, dir: &std::path::Path, mut m: config::LlamaModel, (vram, ram): (f64, f64), experts: impl Fn(&config::LlamaModel) -> Option<(u32, u32)>,
        layers: impl Fn(&config::LlamaModel) -> Option<u32>) -> config::LlamaModel {
    if let Some(e) = &plan.mmproj {
        m.args.extend(["--mmproj".to_string(), dir.join(&e.name).display().to_string()]);
    }
    m.cpu_moe = false;
    let whole = get::fit(&Plan { moe: false, ..plan.clone() }, vram, ram).0.0 == 0;
    if !whole {
        // a mixture of experts keeps experts in RAM, any other model some of its layers
        match experts(&m) {
            Some((_, in_ram)) => (m.cpu_moe, m.cpu_moe_layers) = (true, in_ram),
            None => m.gpu_layers = layers(&m).map(|l| get::layers_on_card(plan, l, vram)).unwrap_or(0),
        }
    }
    m
}

/// A model that just came: use it, unless another one is running.
fn in_use(a: &mut App, id: &str, label: &str, running: bool) {
    a.settings.setup_done = true;
    a.get.ready = label.to_string();
    if running || (a.server == Server::Down && a.op.is_none()) {
        a.paths.use_model(id, &a.settings);
        set_backend(&a.paths);
        a.port.store(a.paths.port, Ordering::Relaxed);
        a.settings.preset = Some(id.to_string());
        a.speed = Speed::new();
        a.error = None;
        sync_sharing(a);
    }
    a.settings.save(&a.paths.settings);
    push_gateway(a);
    notify(a, &format!("{label} is ready"), if a.paths.preset == id { "Open the panel to chat with it." } else { "It's in the model list." });
    if !running && a.paths.preset == id && !a.halted {
        begin(a, Op::Start);
    }
    kick(a);
}

/// A bigger one, through Strata: it downloads the model, saves it as a preset and starts it.
fn start_big(a: &mut App, b: &'static get::Big) {
    if a.op.is_some() {
        a.get.error = "Wait for the current step to finish, then click Get again.".into();
        return;
    }
    if let Some(free) = net::disk_free(&crate::win::local_data().unwrap_or_default()).filter(|f| *f < b.bytes() + (8 << 30)) {
        a.get.error = format!("Not enough space: {} needs about {}, and {} is free on that disk.", b.label, get::size_text(b.bytes() + (8 << 30)), get::size_text(free));
        return;
    }
    log(&format!("get: {} through Strata", b.key));
    // Strata starts the model itself at the end, and it needs the port and the card
    let old = a.paths.port;
    if a.server != Server::Down {
        begin(a, Op::Stop);
    }
    let (port, logs) = (a.settings.strata_port, a.paths.log_dir.clone());
    run(a, b.key, b.label, b.bytes(), move |ctl| {
        let until = Instant::now() + Duration::from_secs(90);
        while [old, port].iter().any(|p| strata::health(*p) != Server::Down) {
            if ctl.stopped() {
                return Err(STOPPED.into());
            }
            if Instant::now() > until {
                return Err("the model that's running now didn't stop".into());
            }
            ctl.say("Stopping the model that's running now");
            std::thread::sleep(Duration::from_millis(500));
        }
        get::get_big(b, port, &logs, ctl)
    }, move |a, r| {
        // Strata may be new here: from now on the tray looks for it
        if setup::strata().is_some() && !a.settings.may_look(setup::STRATA) {
            a.settings.look_for.get_or_insert_with(Vec::new).push(setup::STRATA.into());
        }
        a.paths.look(&a.settings);
        load_presets(a, true);
        match r {
            Ok(()) => in_use(a, b.key, b.label, true),
            Err(e) => {
                a.settings.save(&a.paths.settings);
                failed(a, e)
            }
        }
    });
}

/// The tray is quitting: a download stops where it is (it can go on later), and so does Strata's.
pub fn end(a: &App) {
    if let Some(x) = &a.get.active {
        x.ctl.stop.store(true, Ordering::Relaxed);
        let until = Instant::now() + Duration::from_secs(2);
        while !x.ended.load(Ordering::Relaxed) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_model_is_set_up_for_the_pc() {
        let picks = get::picks();
        let dir = std::path::Path::new(r"C:\models\x");
        let set = |p: &Plan, vram: f64, moe: Option<(u32, u32)>| suit(p, dir, config::LlamaModel { cpu_moe: true, ..Default::default() }, (vram, 32.0), |_| moe, |_| Some(48));
        // the whole model on the card, with its pictures file
        let m = set(&picks[3], 12.0, None);
        assert_eq!((m.cpu_moe, m.gpu_layers), (false, 999));
        assert_eq!(m.senses(), Some((dir.join("mmproj-BF16.gguf"), true)));
        // experts in RAM; and on a big enough card, none
        let m = set(&picks[4], 12.0, Some((30, 11)));
        assert_eq!((m.cpu_moe, m.cpu_moe_layers, m.gpu_layers), (true, 11, 999));
        assert!(!set(&picks[4], 32.0, Some((30, 1))).cpu_moe);
        // a dense one that's too big: some layers on the card; without a card, none
        let m = set(&Plan { mmproj: None, ..picks[3].clone() }, 6.0, None);
        assert!(!m.cpu_moe && (10..40).contains(&m.gpu_layers) && m.senses().is_none());
        assert_eq!(set(&picks[3], 0.0, None).gpu_layers, 0);
    }

    #[test]
    fn a_row_says_whats_here() {
        let p = &get::picks()[2];
        let mut s = Settings::default();
        let pc = (8.0, 16.0);
        let r = row(&s, pc, p, false);
        assert_eq!((r.state, r.size.as_str()), (0, "5.7 GB")); // its pictures file stays out on this card
        s.get_unfinished = vec![p.clone()];
        let r = row(&s, pc, p, false);
        assert_eq!((r.state, r.size.as_str()), (2, "6.6 GB"));
        s.llama_models = vec![config::LlamaModel { gguf: PathBuf::from(r"D:\x").join(&p.files[0].name), ..Default::default() }];
        assert_eq!(row(&s, pc, p, false).state, 3);
    }
}
