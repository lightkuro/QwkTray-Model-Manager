#![windows_subsystem = "windows"]
//! QwkTray: a notification-area icon and flyout panel for local AI models.
//! Shows Qwen's state and the machine's memory at a glance, starts/stops/unloads it with no console window,
//! starts with Windows, and warns about full memory and slowdowns.

mod addons;
mod arrange;
mod basalt;
mod config;
mod ctxscale;
mod docs;
mod engine;
mod files;
mod folders;
mod gateway;
mod get;
mod get_ui;
mod gguf;
mod guide;
#[cfg_attr(unix, path = "linux/cputemp.rs")]
mod cputemp;
mod hotspot;
mod icons;
mod image_apps;
mod jobs;
mod link;
#[cfg(unix)]
mod linux;
mod llama;
mod mcp;
mod monitor;
mod net;
mod packs;
mod pictures;
mod residency;
mod services;
mod setup;
mod setups;
mod speedtest;
mod share;
mod strata;
mod sys;
#[cfg(windows)]
mod temp_link;
#[cfg_attr(unix, path = "linux/tempget.rs")]
mod tempget;
#[cfg_attr(unix, path = "linux/tray.rs")]
mod tray;
mod turns;
mod update;
#[cfg_attr(unix, path = "linux/win.rs")]
mod win;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use config::{BASALT_PREFIX, LLAMA_PREFIX, PRESET, Paths, Preset, Rest, Settings};
use engine::{Engine, Own, plain};
use monitor::{MemoryWatch, Sample, Speed, SpillWatch};
use strata::Server;

slint::include_modules!();
include!(concat!(env!("OUT_DIR"), "/mirror.rs"));

static LOG: OnceLock<PathBuf> = OnceLock::new();

/// Set while the tray starts the model in use itself (llama.cpp, Basalt): who runs it, the logs folder and its name,
/// for the poller.
static OWN_ACTIVE: Mutex<Option<(Engine, PathBuf, String)>> = Mutex::new(None);

fn set_backend(p: &Paths) {
    *OWN_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = p.own.as_ref().map(|m| (m.engine(), p.log_dir.clone(), m.name().to_string()));
}

pub fn log(msg: &str) {
    let Some(path) = LOG.get() else { return };
    let [year, month, day, hour, minute, second] = win::now_parts();
    let line = format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} {msg}\n");
    if std::fs::metadata(path).map(|m| m.len() > 512 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    /// Start the server; the model loads now or on the first request (Settings › General).
    Start,
    /// Stop the running preset and start the one just picked in the model list.
    Switch,
    /// The same at sign-in, quietly.
    Boot,
    Stop,
    Restart,
    Unload,
    Load,
    /// Measuring a model's speed with a small context (its own thread does the starting and stopping).
    Test,
}

// Commands a second copy can send (QwkTray.exe --start / --stop / --panel / --unload / --load / --quit / --chat / --settings).
const COMMANDS: [&str; 15] = ["", "start", "stop", "panel", "unload", "load", "quit", "chat", "settings", "halt", "resume", "speed-test", "benchmark", "self-test", "updates"];

struct App {
    paths: Paths,
    settings: Settings,
    ui: PanelWindow,
    tray: Rc<tray::Tray>,
    server: Server,
    sample: Sample,
    /// the panel's last status (logged when it changes)
    shown_status: &'static str,
    speed: Speed,
    watch: MemoryWatch,
    op: Option<Op>,
    error: Option<(String, String)>,
    visible: bool,
    anchor: (i32, i32),
    placed: Option<(i32, i32)>,
    hidden_at: Instant,
    /// when a click elsewhere last closed or shrank the panel, and whether that click's button is still down
    away_at: Instant,
    away_held: Arc<AtomicBool>,
    styled: isize,
    poll: mpsc::Sender<()>,
    fast: Arc<AtomicBool>,
    /// the GPU hotspot module is on (the poller keeps NVAPI open only while it is)
    hotspot_on: Arc<AtomicBool>,
    polled: bool,
    autostart_boot: bool,
    pending: Option<String>,
    toast: slint::Timer,
    bars: Rc<VecModel<BarInfo>>,
    tiles: Rc<VecModel<TileInfo>>,
    panel_cfg: String,
    preview_key: String,
    port: Arc<AtomicU16>,
    spill: SpillWatch,
    /// shrunk to the mini widget, and its place. Widget and panel share their top left corner, so the logo stays put
    mini: bool,
    mini_at: Option<(i32, i32)>,
    /// where the widget was when the panel opened from it: it goes back there, unless the panel was dragged meanwhile
    mini_from: Option<(i32, i32)>,
    /// How far the window reaches past the panel at its left, for what the Models tab opened there.
    side_shift: i32,
    /// a folder's models beside the model menu (its own window), whether it's showing, and its folder's row
    list: Option<ListWindow>,
    list_on: bool,
    list_y: f32,
    presets: Vec<Preset>,
    presets_at: Option<Instant>,
    switch_from: Option<(String, u16)>,
    moved_at: Instant,
    /// llama.cpp: when it last served something (for the idle stop) and its request count then
    llama_active: Instant,
    llama_reqs: i64,
    /// when the text model's server last answered something, and (model, its count of requests) then
    text_used: Option<Instant>,
    text_reqs: (String, i64),
    /// a file dialog is open over the panel (losing focus to it mustn't hide the panel)
    picking: bool,
    /// the model lists (the panel's switcher, Settings › Models) and the widget's choices, updated in place
    /// so a row under the mouse keeps its hover between readings
    models: Rc<VecModel<ModelInfo>>,
    all_models: Rc<VecModel<ModelInfo>>,
    mini_stats: Rc<VecModel<BarInfo>>,
    mini_keys: Rc<VecModel<PinInfo>>,
    /// the full settings window while it's open (a second PanelWindow in its "full" mode)
    full: Option<PanelWindow>,
    /// Settings › Models' voice and image rows, and the panel's "on the GPU" chips
    services: Rc<VecModel<ModelInfo>>,
    gpu_chips: Rc<VecModel<PinInfo>>,
    voice_models: Rc<VecModel<PinInfo>>,
    /// what the Claude model rows were last built from (rebuilt only on change, so hover survives)
    mcp_key: String,
    packs_key: String,
    /// "Keep offline" in the ☰ menu: the gateway stays closed and nothing starts until it's turned off, or Start
    halted: bool,
    /// the add-ons in their folder, and the one waiting for "Turn on"
    addons: Vec<addons::Addon>,
    addon_ask: Option<String>,
    /// an app has the model running with another context than the user set: (model, context, app), until it's unloaded
    app_ctx: Option<(String, u32, String)>,
    /// the context the text model was last started with, and Strata presets that keep one from an app until the next start
    run_ctx: u32,
    ctx_touched: std::collections::HashSet<String>,
    /// what's going on wasn't the user's doing: no notification
    quiet: bool,
    /// Jan's models folder, looked up once at start (for "Use Jan's models" and "from Jan")
    jan_dir: Option<PathBuf>,
    /// the panel's selected model tab: "" for the text model, else a voice or image model's id
    mtab: String,
    /// Settings › Panel's editor: every reading and button with its place, what's being dragged, and what to undo
    edit_blocks: Rc<VecModel<EditBlock>>,
    drag: Option<PanelDrag>,
    edit_undo: Vec<PanelSetup>,
    /// when the panel's status last changed (the progress bar counts from it)
    status_since: Instant,
    /// the first-run page: what's ticked, what was found, and whether it's looking now
    welcome: Welcome,
    /// the Installs page, and the download that's running
    get: get_ui::Get,
    /// Extensions › Add an image app: what the Test button found, and how that went (0 not tested, 1 testing,
    /// 2 found, 3 not found), for which "kind|address"
    app_test: (String, i32, String),
    /// and the file that starts it, if one was picked
    app_start: PathBuf,
    /// the running model whose settings changed since it started (needs a restart to use them)
    restart_hint: Option<String>,
    /// the model whose speed is being tested
    testing: String,
    /// several in a row: the ones picked, still to come, how many there were, what went wrong, and what it waits for
    tests: Tests,
    /// sharing: the LAN forwarder while it runs, this PC's tailnet name, and what went wrong last
    lan: Option<share::Lan>,
    tailnet_name: Option<String>,
    share_error: String,
    sharing_busy: bool,
    /// Multi-device sharing: pairing now, what went wrong with it, and since when Tailscale is asked (or wouldn't pass the port on)
    two_joining: bool,
    two_msg: String,
    two_busy: bool,
    two_failed: Option<Instant>,
}

/// The speed tests asked for.
#[derive(Default)]
struct Tests {
    picked: BTreeSet<String>,
    queue: VecDeque<String>,
    total: usize,
    done: usize,
    /// model -> why it couldn't be tested
    failed: BTreeMap<String, String>,
    waiting: String,
    /// a model was running: start it again after the last one
    was_up: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` on the app state. Every entry point is queued on the event loop, so this never nests.
fn app(f: impl FnOnce(&mut App)) {
    APP.with(|a| {
        if let Ok(mut a) = a.try_borrow_mut() {
            if let Some(a) = a.as_mut() {
                f(a);
            }
        }
    });
}

/// Run `f` on the window's own thread. When that takes long the window stands still meanwhile, so the log says what did it.
#[track_caller]
fn later(f: impl FnOnce(&mut App) + Send + 'static) {
    let (at, asked) = (std::panic::Location::caller().line(), Instant::now());
    let _ = slint::invoke_from_event_loop(move || {
        let (waited, t) = (asked.elapsed().as_millis(), Instant::now());
        app(f);
        let took = t.elapsed().as_millis();
        if took >= 200 {
            log(&format!("the window stood still for {took} ms (line {at})"));
        } else if (500..60_000).contains(&waited) {
            log(&format!("the window was busy for {waited} ms (seen from line {at})"));
        }
    });
}

/// Keep each model row's list of context choices when its contents haven't changed: a new list every refresh made
/// every row count as changed, so the panel rebuilt them and their hover highlight (and an open dropdown) flickered.
fn keep_lists(model: &VecModel<ModelInfo>, rows: &mut [ModelInfo]) {
    for r in rows.iter_mut() {
        if let Some(old) = (0..model.row_count()).filter_map(|i| model.row_data(i)).find(|o| o.name == r.name) {
            if old.ctx_choices.iter().eq(r.ctx_choices.iter()) {
                r.ctx_choices = old.ctx_choices.clone();
            }
            if old.setups.iter().eq(r.setups.iter()) {
                r.setups = old.setups.clone();
            }
        }
    }
}

/// The words and fonts for Linux. (The other windows get them from the panel, with everything else.)
#[cfg(unix)]
fn linux_looks(b: &Bridge) {
    b.set_linux(true);
    let font = win::ui_font();
    b.set_font(font.into());
    b.set_title_font(font.into());
}

/// Update a list model in place (so hover states and tooltips don't reset every second).
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, data: Vec<T>) {
    if model.row_count() != data.len() {
        model.set_vec(data);
        return;
    }
    for (i, row) in data.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(feature = "snapshot")]
    if args.iter().any(|a| a == "--snapshot") {
        return snapshot::run(args.get(1).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("shots")));
    }
    if args.iter().any(|a| a == "--probe") {
        return probe();
    }
    // Claude Desktop / Claude Code start this as an MCP server: no window, no tray, just stdin/stdout
    if args.iter().any(|a| a == "--mcp") {
        return mcp::run();
    }
    let command = args.iter().find_map(|a| {
        let a = a.trim_start_matches('-');
        COMMANDS.iter().position(|c| !c.is_empty() && *c == a)
    });
    let autostart_boot = args.iter().any(|a| a == "--autostart");
    // opened from the app menu on Linux: that shows the panel, as the icon may not be there to click
    #[cfg(unix)]
    let command = command.or((!autostart_boot).then_some(3));

    if !win::single_instance() {
        // Already running: pass the command on (a plain second launch opens the panel).
        tray::send_to_running(command.unwrap_or(3));
        return;
    }

    let paths = Paths::discover();
    let _ = LOG.set(paths.log_dir.join("tray.log"));
    log(&format!("tray {} started{} (strata: {})", env!("CARGO_PKG_VERSION"),
                 if autostart_boot { " at sign-in" } else { "" }, paths.strata.display()));
    std::panic::set_hook(Box::new(|info| log(&format!("PANIC: {info}"))));

    let dark = win::system_dark();
    #[cfg(windows)]
    let border = if dark { winit::platform::windows::Color::from_rgb(0x3A, 0x3A, 0x3A) } else { winit::platform::windows::Color::from_rgb(0xD6, 0xD6, 0xD6) };
    let backend = slint::BackendSelector::new();
    #[cfg(unix)]
    let backend = backend.with_winit_event_loop_builder(win::event_loop());
    backend
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(move |attrs| {
            #[cfg(unix)]
            return win::attributes(attrs, ON_TASKBAR.get()).with_visible(false).with_active(!QUIET.get());
            #[cfg(windows)]
            use winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};
            #[cfg(windows)]
            attrs
                .with_skip_taskbar(!ON_TASKBAR.get())
                .with_undecorated_shadow(true)
                .with_corner_preference(CornerPreference::Round)
                .with_border_color(Some(border))
                .with_visible(false)
                .with_active(!QUIET.get())
        })
        .select()
        .expect("no winit backend");

    let lost = Settings::rescue(&paths.settings);
    let mut settings = Settings::load(&paths.settings);
    if let Some((why, copy)) = &lost {
        log(&format!("the settings file can't be read ({why}): starting with the usual settings, {}",
                     copy.as_ref().map(|c| format!("the old file is kept as {c}")).unwrap_or("saving nothing, as it couldn't be copied".into())));
        settings.hold = copy.is_none();
        settings.save(&paths.settings); // or it would be copied again at the next start
    }
    // Starting with Windows is the user's choice (first-run page, Settings, Task Manager); only a moved exe is fixed.
    config::refresh_autostart_path(&paths.exe);
    settings.autostart_registered = true;
    speedtest::recover(&test_tools(&paths, &settings));

    let ui = PanelWindow::new().expect("panel");
    #[cfg(unix)]
    linux_looks(&ui.global::<Bridge>());
    ui.global::<Theme>().set_dark(dark);
    let bars = Rc::new(VecModel::<BarInfo>::default());
    let tiles = Rc::new(VecModel::<TileInfo>::default());
    let b = ui.global::<Bridge>();
    b.set_bars(ModelRc::from(bars.clone()));
    b.set_tiles(ModelRc::from(tiles.clone()));
    let models = Rc::new(VecModel::<ModelInfo>::default());
    let all_models = Rc::new(VecModel::<ModelInfo>::default());
    let mini_stats = Rc::new(VecModel::<BarInfo>::default());
    let mini_keys = Rc::new(VecModel::<PinInfo>::default());
    b.set_models(ModelRc::from(models.clone()));
    b.set_all_models(ModelRc::from(all_models.clone()));
    b.set_mini_stats(ModelRc::from(mini_stats.clone()));
    b.set_mini_keys(ModelRc::from(mini_keys.clone()));
    let services = Rc::new(VecModel::<ModelInfo>::default());
    let gpu_chips = Rc::new(VecModel::<PinInfo>::default());
    b.set_services(ModelRc::from(services.clone()));
    b.set_gpu_chips(ModelRc::from(gpu_chips.clone()));
    let voice_models = Rc::new(VecModel::<PinInfo>::default());
    b.set_voice_models(ModelRc::from(voice_models.clone()));
    wire_ui(&ui);

    let tray = Rc::new(tray::Tray::create(
        |ev| match ev {
            tray::Event::Click(x, y) => later(move |a| toggle_panel(a, Some((x, y)))),
            tray::Event::Ipc(code) => later(move |a| ipc(a, code)),
            tray::Event::ThemeChanged => later(|a| {
                let dark = win::system_dark();
                a.ui.global::<Theme>().set_dark(dark);
                a.full.iter().for_each(|w| w.global::<Theme>().set_dark(dark));
            }),
            tray::Event::Refresh => later(refresh),
        },
        |name| later(move |a| action(a, name)),
    ));
    tray::TRAY_SELF.with(|t| *t.borrow_mut() = Some(Rc::downgrade(&tray)));

    let (tx, rx) = mpsc::channel::<()>();
    let fast = Arc::new(AtomicBool::new(false));
    let mut paths = paths;
    paths.look(&settings);
    if let Some(p) = settings.preset.clone() {
        paths.use_model(&p, &settings);
    }
    set_backend(&paths);
    let port = Arc::new(AtomicU16::new(paths.port));
    let hotspot_on = Arc::new(AtomicBool::new(settings.ext("hotspot")));
    tempget::ON.store(settings.ext("cputemp"), Ordering::Relaxed);
    start_polling(port.clone(), rx, fast.clone(), hotspot_on.clone());

    let jan_dir = settings.may_look(setup::JAN).then(folders::jan_models_dir).flatten();
    let welcome = Welcome::new(&settings);
    let get = get_ui::Get::new(&ui.global::<Bridge>());
    let addons = addons::load(&addons::dir(&paths.settings));
    let a = App {
        paths,
        settings,
        ui,
        tray,
        server: Server::Down,
        sample: Sample { ram: sys::ram(), ..Default::default() },
        shown_status: "",
        speed: Speed::new(),
        watch: MemoryWatch::new(),
        op: None,
        error: None,
        visible: false,
        anchor: (0, 0),
        placed: None,
        hidden_at: Instant::now() - Duration::from_secs(5),
        away_at: Instant::now() - Duration::from_secs(5),
        away_held: Arc::default(),
        styled: 0,
        poll: tx,
        fast,
        hotspot_on,
        polled: false,
        autostart_boot,
        pending: command.map(|c| COMMANDS[c].to_string()),
        toast: slint::Timer::default(),
        bars,
        tiles,
        panel_cfg: String::new(),
        preview_key: String::new(),
        port,
        spill: SpillWatch::new(),
        mini: false,
        mini_at: None,
        mini_from: None,
        side_shift: 0,
        list: None,
        list_on: false,
        list_y: 0.0,
        presets: vec![],
        presets_at: None,
        switch_from: None,
        moved_at: Instant::now(),
        llama_active: Instant::now(),
        llama_reqs: 0,
        text_used: None,
        text_reqs: Default::default(),
        picking: false,
        models,
        all_models,
        mini_stats,
        mini_keys,
        full: None,
        services,
        gpu_chips,
        voice_models,
        mcp_key: String::new(),
        packs_key: String::new(),
        halted: false,
        addons,
        addon_ask: None,
        app_ctx: None,
        run_ctx: 0,
        ctx_touched: Default::default(),
        quiet: false,
        testing: String::new(),
        tests: Tests::default(),
        jan_dir,
        mtab: String::new(),
        edit_blocks: Rc::new(VecModel::default()),
        drag: None,
        edit_undo: vec![],
        status_since: Instant::now(),
        welcome,
        get,
        app_test: (String::new(), 0, String::new()),
        app_start: PathBuf::new(),
        restart_hint: None,
        lan: None,
        tailnet_name: None,
        share_error: String::new(),
        sharing_busy: false,
        two_joining: false,
        two_msg: String::new(),
        two_busy: false,
        two_failed: None,
    };
    let hub_settings = a.settings.clone();
    let hub_logs = a.paths.log_dir.clone();
    APP.with(|cell| *cell.borrow_mut() = Some(a));
    if hub_settings.ext("gateway") {
        start_gateway(hub_settings, hub_logs);
    }
    app(sync_addons);
    app(|a| load_presets(a, true)); // the gateway needs every model's name, not just the current one
    app(refresh);
    app(sync_sharing);
    // once the event loop runs: a window shown before that never appears
    later(move |a| {
        if let Some((why, copy)) = lost {
            a.ui.global::<Bridge>().set_lost(lost_text(&why, copy.as_deref()).into());
            open_full(a, Some("general"));
        } else if !a.settings.setup_done {
            open_full(a, Some("welcome"));
        }
    });

    let _ = slint::run_event_loop_until_quit();
    app(|a| a.tray.remove());
    log("tray quit");
}

/// What Settings says when the settings file couldn't be read.
fn lost_text(why: &str, copy: Option<&str>) -> String {
    let next = match copy {
        Some(c) => format!("Your old file is kept as {c}. To get your settings back: quit QwkTray, fix the copy and save it as tray-settings.json."),
        None => "The file couldn't be copied either, so it's left as it is, and what you change now isn't saved. Quit QwkTray, fix the file and start again.".into(),
    };
    format!("QwkTray couldn't read its settings file, so it started with the usual settings. {next}\n\nWhat's wrong: {why}")
}

/// `QwkTray.exe --probe`: read everything once and print what the panel would show (for checking from a shell).
fn probe() {
    let paths = Paths::discover();
    let settings = Settings::load(&paths.settings);
    let (gpu_name, vram_total) = sys::gpu_info().unwrap_or_default();
    let mut counters = sys::GpuCounters::open();
    let mut cpu = sys::CpuLoad::default();
    if let Some(c) = &mut counters {
        c.read();
        cpu.read(&c.engines());
    }
    std::thread::sleep(Duration::from_millis(300));
    let mut paths = paths;
    paths.look(&settings);
    if let Some(p) = &settings.preset {
        paths.use_model(p, &settings);
    }
    set_backend(&paths);
    let hotspot = settings.ext("hotspot").then(hotspot::Hotspot::open).flatten();
    let hotspot_now = hotspot.as_ref().and_then(|h| h.read());
    let mut sample = read_sample(paths.port, &mut counters, &gpu_name, vram_total, &mut None, hotspot_now);
    (sample.cpu, sample.models) = cpu.read(&counters.as_ref().map(|c| c.engines()).unwrap_or_default());
    sample.cpu_temp = cputemp::read();
    println!("cpu: {:?} %, temperature {:?}; models {:?}", sample.cpu, sample.cpu_temp, sample.models);
    let health = sample.health.unwrap_or(Server::Down);
    if let Some(m) = sample.mem {
        println!("gpu memory: {:.1} GB used, {:.1} GB shared; text model {} dedicated, {} shared", m.used, m.shared,
                 m.qwen_dedicated.map(|v| format!("{v:.1} GB")).unwrap_or("-".into()), m.qwen_shared.map(|v| format!("{v:.1} GB")).unwrap_or("-".into()));
    }
    let mut speed = Speed::new();
    if let Some(m) = &sample.metrics {
        speed.update(m);
    }
    speed.remembered = settings.last_speeds.get(&paths.preset).copied();
    speed.tested = tested(&settings, &paths.preset).filter(|(_, fresh)| *fresh).map(|(t, _)| t.tok_s);
    let live = health != Server::Down;
    let v = monitor::build(&settings, &sample, &speed, health == Server::Ready, live);
    println!("status: {health:?}");
    for b in v.main.into_iter().chain(v.bars) {
        println!("bar  {:<14} {:<12} {:<10} {:>3.0}%  level {}  | {}", b.cap_label, b.value.to_string() + &b.total, b.short, b.fraction * 100.0, b.level, b.tip);
    }
    for t in v.tiles {
        println!("tile {:<12} {:<10} level {} spark {} | {}", t.label, t.value, t.level, !t.spark.is_empty(), t.tip);
    }
}

/// The Bridge callbacks: the same for the panel and the full settings window, except closing.
fn wire_bridge(b: &Bridge, full: bool) {
    wire_ctx(b);
    b.on_action(|name| {
        let name = name.to_string();
        later(move |a| action(a, &name));
    });
    b.on_toggle(|name, on| {
        let name = name.to_string();
        later(move |a| toggle(a, &name, on));
    });
    b.on_choose(|kind, value| {
        let (kind, value) = (kind.to_string(), value.to_string());
        later(move |a| choose(a, &kind, &value));
    });
    if full {
        b.on_close(|| later(close_full));
    } else {
        b.on_close(|| later(hide_panel));
    }
    b.on_edit_move(|key, x, y| {
        let key = key.to_string();
        later(move |a| edit_move(a, &key, x, y));
    });
    b.on_edit_drop(|| later(edit_drop));
    b.on_edit_cancel(|| later(|a| {
        a.drag = None;
        fill_editor(a);
    }));
    b.on_choose_idle(|min| {
        later(move |a| {
            a.settings.idle_unload_min = Some(min.max(0) as u32);
            a.settings.save(&a.paths.settings);
            log(&format!("unload when idle: {min} min"));
            if matches!(a.server, Server::Ready | Server::Unloaded) {
                toast(a, "Applies the next time the model starts");
            }
            refresh(a);
        });
    });
}

/// The panel lost the keyboard: close it, leave it, or shrink it, as the user picked. Its own list doesn't count.
fn clicked_away(a: &mut App) {
    if !a.visible || a.mini || a.picking || list_in_front(a) {
        return;
    }
    if a.settings.close_on_blur {
        hide_panel(a);
    } else if shrinks(a) {
        shrink(a);
    } else {
        return;
    }
    // the click may be on the tray icon, which says so once the button is up, however long that takes
    a.away_at = Instant::now();
    if win::button_down() {
        let held = a.away_held.clone();
        held.store(true, Ordering::Relaxed);
        std::thread::spawn(move || {
            while win::button_down() {
                std::thread::sleep(Duration::from_millis(30));
            }
            // the icon's own word comes about now
            std::thread::sleep(Duration::from_millis(300));
            held.store(false, Ordering::Relaxed);
        });
    }
}

/// The user picked "Shrink" for a click elsewhere.
fn shrinks(a: &App) -> bool {
    !a.settings.close_on_blur && a.settings.mini_widget && a.settings.mini_on_blur
}

fn wire_ui(ui: &PanelWindow) {
    let b = ui.global::<Bridge>();
    wire_bridge(&b, false);
    b.on_show_list(|folder, y| {
        let folder = folder.to_string();
        later(move |a| show_list(a, &folder, y));
    });
    // a model of the list is being renamed: the text box is in its row there
    b.on_list_rename(|id| {
        let id = id.to_string();
        later(move |a| {
            let Some(w) = a.list.as_ref().filter(|_| a.list_on) else { return };
            let b = w.global::<Bridge>();
            if b.get_renaming() != id.as_str() && !a.ui.global::<Bridge>().get_pinned_models().iter().any(|m| m.name == id.as_str()) {
                b.set_renaming(id.as_str().into());
                if !id.is_empty() {
                    to_front(hwnd_of(w));
                }
            }
        });
    });
    // Dragging the top of the panel (when allowed): Windows moves the window while the button is held.
    let weak = ui.as_weak();
    b.on_drag(move || {
        if let Some(ui) = weak.upgrade() {
            // a quick click is over before this runs: there's nothing to drag then
            if !win::button_down() {
                return;
            }
            #[cfg(unix)]
            DRAGGED.set(true);
            ui.window().with_winit_window(|w| {
                let _ = w.drag_window();
            });
            win::end_drag_after(hwnd_of(&ui));
        }
    });

    ui.window().on_close_requested(|| {
        later(hide_panel);
        slint::CloseRequestResponse::KeepWindowShown
    });
    ui.window().on_winit_window_event(|_, ev| {
        match ev {
            winit::event::WindowEvent::Focused(false) => later(clicked_away),
            winit::event::WindowEvent::Resized(_) => later(|a| {
                if a.visible {
                    place(a);
                }
            }),
            winit::event::WindowEvent::Moved(p) => {
                let pos = (p.x, p.y);
                // (Linux' desktops move windows by themselves too, to fit them on the screen: that isn't the user's choice)
                #[cfg(unix)]
                if !DRAGGED.get() {
                    return EventResult::Propagate;
                }
                later(move |a| {
                    if a.visible && a.placed != Some(pos) && pos.0 > -30000 {
                        a.moved_at = Instant::now();
                    }
                    if a.mini {
                        // the widget was dragged: that's its place now
                        if a.placed != Some(pos) && pos.0 > -30000 {
                            a.mini_at = Some(pos);
                            a.placed = Some(pos);
                        }
                        return;
                    }
                    if a.visible && a.settings.movable && a.placed != Some(pos) && pos.0 > -30000 {
                        a.placed = Some(pos);
                        a.mini_from = None; // from here on the widget goes where the panel is
                        a.settings.panel_pos = Some((pos.0 + a.side_shift, pos.1));
                        a.settings.save(&a.paths.settings);
                        a.ui.global::<Bridge>().set_opt_has_position(true);
                    }
                });
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

fn start_polling(port: Arc<AtomicU16>, rx: mpsc::Receiver<()>, fast: Arc<AtomicBool>, hotspot_on: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let (gpu_name, vram_total) = sys::gpu_info().unwrap_or_default();
        let mut counters = sys::GpuCounters::open();
        let r = sys::ram();
        log(&format!("readings: GPU {} {:.1} GB, VRAM in use {}, RAM {:.1}/{:.1} GB",
                     if gpu_name.is_empty() { "unknown" } else { &gpu_name }, vram_total,
                     counters.as_mut().and_then(|c| c.read()).map(|m| format!("{:.1} GB, shared {:.1} GB", m.used, m.shared)).unwrap_or("unavailable".into()),
                     r.used, r.total));
        let mut started: Option<(u16, f64)> = None;
        let mut hotspot: Option<hotspot::Hotspot> = None;
        let mut cpu = sys::CpuLoad::default();
        let mut keeper = tempget::Keeper::new();
        loop {
            if !hotspot_on.load(Ordering::Relaxed) {
                hotspot = None; // unload NVAPI while the module is off
            } else if hotspot.is_none() {
                hotspot = hotspot::Hotspot::open();
            }
            let hotspot_now = hotspot.as_ref().and_then(|h| h.read());
            #[cfg(unix)]
            let hotspot_now = hotspot_now.or_else(|| hotspot_on.load(Ordering::Relaxed).then(linux::sys::amd_hotspot).flatten());
            let mut sample = read_sample(port.load(Ordering::Relaxed), &mut counters, &gpu_name, vram_total, &mut started, hotspot_now);
            let mut pids = counters.as_ref().map(|c| c.engines()).unwrap_or_default();
            pids.extend(sys::SERVICE_PIDS.lock().unwrap_or_else(|e| e.into_inner()).iter());
            pids.sort();
            pids.dedup();
            (sample.cpu, sample.models) = cpu.read(&pids);
            sample.cpu_temp = cputemp::read();
            keeper.keep(sample.cpu_temp.is_some_and(|t| t.1 == "PawnIO"));
            later(move |a| on_poll(a, sample));
            let wait = if fast.load(Ordering::Relaxed) { 1000 } else { 3000 };
            if let Err(mpsc::RecvTimeoutError::Disconnected) = rx.recv_timeout(Duration::from_millis(wait)) {
                break;
            }
            while rx.try_recv().is_ok() {}
        }
    });
}

/// One round of readings: the server, Strata's metrics, Windows' GPU counters, RAM.
fn read_sample(port: u16, counters: &mut Option<sys::GpuCounters>, gpu_name: &str, vram_total: f64, started: &mut Option<(u16, f64)>,
               hotspot: Option<u32>) -> Sample {
    let own = OWN_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let health = own.as_ref().map(|o| o.0).unwrap_or_default().health(port);
    let metrics = if let Some((engine, log_dir, name)) = &own {
        *started = None;
        (health == Server::Ready).then(|| engine.metrics(port)).flatten().map(|mut m| {
            m.started = engine.started(log_dir, name);
            m
        })
    } else if health != Server::Down {
        if started.map(|s| s.0) != Some(port) {
            *started = strata::started(port).map(|t| (port, t));
        }
        strata::metrics(port).map(|mut m| {
            m.started = started.map(|s| s.1);
            m
        })
    } else {
        *started = None;
        None
    };
    let mem = counters.as_mut().and_then(|c| c.read());
    // Strata's reading has temperature and load; Windows' counters cover the time Qwen is off.
    // The hotspot is read straight from NVIDIA's driver, so it fits whichever GPU reading there is.
    let mut gpu = match (metrics.as_ref().and_then(|m| m.gpu), mem) {
        (Some(g), _) => Some(g),
        (None, Some(m)) if vram_total > 0.0 => Some(sys::Gpu { used: m.used, total: vram_total, ..Default::default() }),
        _ => None,
    };
    if let Some(g) = gpu.as_mut() {
        g.hotspot = hotspot;
    } else if hotspot.is_some() {
        gpu = Some(sys::Gpu { hotspot, ..Default::default() });
    }
    #[cfg(unix)]
    if let Some(g) = gpu.as_mut() {
        linux::sys::complete(g);
    }
    Sample { health: Some(health), metrics, gpu, gpu_name: gpu_name.to_string(), ram: sys::ram(), mem, ..Default::default() }
}

fn kick(a: &App) {
    let _ = a.poll.send(());
}

fn on_poll(a: &mut App, sample: Sample) {
    keep_on_top(a);
    for (id, name) in addons::changed() {
        if let Some(g) = a.settings.addons.get_mut(&id) {
            g.on = false;
        }
        a.settings.save(&a.paths.settings);
        a.tray.notify(&format!("{name} is off"), "Its files changed since you turned it on. Look over the change, then turn it on again in Settings › Extensions.");
    }
    let health = sample.health.unwrap_or(Server::Down);
    let before = a.server;
    a.server = health;
    if let Some(m) = sample.metrics.as_ref().filter(|_| health == Server::Ready) {
        let now = (a.paths.preset.clone(), m.total_requests);
        if m.running > 0 || (a.text_reqs.0 == now.0 && a.text_reqs.1 != now.1) {
            a.text_used = Some(Instant::now());
        }
        a.text_reqs = now;
    }
    // gone or unloaded by itself (idle, or for another model): the context an app had it with goes too
    if a.app_ctx.is_some() && a.op.is_none() && before == Server::Ready && matches!(health, Server::Down | Server::Unloaded) && !waited_on(a) {
        app_ctx_over(a);
    }
    // a (re)started server, or another model: make sure it has the chosen thinking default
    if a.paths.own.is_some() {
        own_idle(a, health);
    } else if a.op != Some(Op::Test) && before == Server::Down && health != Server::Down && (a.settings.thinking.is_some() || a.settings.thinking_cap > 0) {
        apply_thinking(a);
    }
    if health == Server::Ready {
        a.error = None;
    }
    // (while switching, a reading can still be the old model's)
    if let Some(m) = sample.metrics.as_ref().filter(|_| !matches!(a.op, Some(Op::Test | Op::Switch))) {
        for (p, v) in a.speed.update(m) {
            if let Some((title, text)) = monitor::verdict_text(v, &p, a.speed.baseline) {
                log(&format!("{title}: {text}"));
                if a.settings.notifications && a.settings.slowdown_alert && a.watch.slow_due() {
                    a.tray.notify(&title, &text);
                }
            }
        }
    }
    if let Some(p) = a.speed.last().filter(|_| a.op != Some(Op::Test)) {
        if a.settings.learn_speed(&a.paths.preset, p.tok_s) {
            a.settings.save(&a.paths.settings);
        }
    }
    a.sample = sample;
    a.sample.spill = a.spill.update(&a.sample, health == Server::Ready);
    if a.sample.spill >= 1.0 {
        let text = format!("{:.1} GB of the model's VRAM moved to shared system memory, so answers are slower. Something else probably took VRAM; once it's freed, Unload then Load puts it back.", a.sample.spill);
        if a.settings.notifications && a.settings.slowdown_alert && a.watch.slow_due() {
            log(&format!("spill: {text}"));
            a.tray.notify("The model spilled out of VRAM", &text);
        }
    }
    let services_loaded = gateway::hub().is_some_and(|h| h.services_in_use());
    let warnings = a.watch.check(&a.sample, services_loaded, a.settings.memory_alert_pct);
    for (title, text) in warnings {
        log(&format!("{title}: {text}"));
        if a.settings.notifications && a.settings.memory_alert {
            a.tray.notify(&title, &text);
        }
    }
    if a.op.is_none() && a.polled && before != health {
        log(&format!("status {before:?} -> {health:?}"));
        if before != Server::Down && health == Server::Down && !a.visible {
            notify(a, "The model stopped", "The server is no longer running. VRAM is free.");
        }
    }
    let first = !a.polled;
    a.polled = true;
    if first {
        // At sign-in the tray takes care of Qwen: the server up, the model unloaded until something asks for it.
        if a.autostart_boot {
            match health {
                Server::Ready if !a.settings.load_on_start && !a.settings.stays(&a.paths.preset) => {
                    log("the model was loaded at sign-in: unloading");
                    begin(a, Op::Unload);
                }
                // (a default model of llama.cpp, Basalt or another preset: the gateway loads it, bring_back)
                Server::Down if a.settings.start_qwen_at_signin && !default_comes(a) && !only_client(a) => begin(a, Op::Boot),
                _ => {}
            }
        }
        if let Some(cmd) = a.pending.take() {
            action(a, &cmd);
        }
    }
    refresh(a);
}

/// The gateway is on, and loads the default model by itself.
fn default_comes(a: &App) -> bool {
    a.settings.ext("gateway") && text_models(a).iter().any(|m| a.settings.is_default(&m.id))
}

/// Set to Client and paired: the other PC runs the models, so nothing starts here by itself.
fn only_client(a: &App) -> bool {
    a.settings.ext("two") && a.settings.ext("gateway") && a.settings.two_mode() == "client" && a.settings.packs_dir.with_file_name("two-pcs.json").is_file()
}

/// A request is waiting on the model in use: through the gateway, or one its own server counts.
fn waited_on(a: &App) -> bool {
    gateway::hub().is_some_and(|h| h.usage(&a.paths.preset).inflight > 0 || h.loading(&a.paths.preset))
        || a.sample.metrics.as_ref().is_some_and(|m| m.running + m.queued > 0)
}

/// The steps with a progress bar.
const TIMED: [&str; 4] = ["starting", "loading", "restarting", "switching"];

fn status_key(a: &App) -> &'static str {
    match a.op {
        Some(Op::Start) | Some(Op::Boot) => "starting",
        Some(Op::Stop) => "stopping",
        Some(Op::Restart) => "restarting",
        Some(Op::Switch) => "switching",
        Some(Op::Unload) => "unloading",
        Some(Op::Load) => "loading",
        Some(Op::Test) => "testing",
        None if a.error.is_some() => "error",
        None => match a.server {
            Server::Ready => "ready",
            // Strata loads the model with the first request (llama.cpp and Basalt while they start): a request waiting on
            // an unloaded model means it's loading, not idle
            Server::Unloaded if a.paths.own.is_some() || waited_on(a) => "loading",
            Server::Unloaded => "unloaded",
            Server::Down => "down",
        },
    }
}

/// Push the current state to the panel, the tray icon/tooltip and the right-click menu.
fn refresh(a: &mut App) {
    if a.full.is_some() {
        get_ui::fill(a);
    }
    push_gateway(a);
    sync_two(a);
    // the flyout is never taller than the screen it's on (it scrolls past that)
    {
        let (x, y) = a.placed.unwrap_or(a.anchor);
        let wa = win::work_area_at(x, y);
        let scale = a.ui.window().scale_factor().max(0.5);
        let h = ((wa.bottom - wa.top) as f32 / scale - 16.0).max(300.0);
        if (a.ui.global::<Bridge>().get_max_h() - h).abs() > 0.5 {
            a.ui.global::<Bridge>().set_max_h(h);
        }
    }
    let key = status_key(a);
    if key != a.shown_status {
        log(&format!("panel: {} -> {key}", if a.shown_status.is_empty() { "-" } else { a.shown_status }));
        // a step that finished: remember how long it took for this model
        let took = a.status_since.elapsed().as_secs_f32();
        let done = if a.shown_status == "loading" { key == "ready" } else { matches!(key, "ready" | "unloaded" | "loading") };
        if TIMED.contains(&a.shown_status) && done {
            let step = format!("{}|{}", a.shown_status, a.paths.preset);
            a.settings.learn_time(&step, took);
            a.settings.save(&a.paths.settings);
        }
        a.shown_status = key;
        a.status_since = Instant::now();
    }
    let (load_frac, load_text) = if TIMED.contains(&key) {
        let usual = a.settings.load_secs.get(&format!("{key}|{}", a.paths.preset)).copied();
        setups::progress(a.status_since.elapsed().as_secs_f32(), usual)
    } else {
        (-1.0, String::new())
    };
    let live = matches!(a.server, Server::Ready | Server::Unloaded);
    let loaded = a.server == Server::Ready;
    a.speed.tested = tested(&a.settings, &a.paths.preset).filter(|(_, fresh)| *fresh).map(|(t, _)| t.tok_s);
    a.speed.remembered = a.settings.last_speeds.get(&a.paths.preset).copied();
    let view = monitor::build(&a.settings, &a.sample, &a.speed, loaded, live);
    // with voice or image models running too, the panel has a tab each; a model's tab shows its own numbers
    let svc = service_rows(a);
    if a.settings.bar_split {
        let on = a.settings.services.iter().filter(|s| svc.iter().any(|m| m.loaded && m.name.as_str() == s.id));
        *sys::SERVICE_PIDS.lock().unwrap_or_else(|e| e.into_inner()) = on.filter_map(|s| sys::port_owner(s.port)).collect();
    }
    if !svc.iter().any(|m| m.loaded && m.name.as_str() == a.mtab) {
        a.mtab.clear();
    }
    let tab_view = (!a.mtab.is_empty()).then(|| model_use(a, &a.mtab)).flatten().map(|u| monitor::model_view(&a.settings, &a.sample, &u));
    let (p_main, p_bars, p_tiles, p_label_w) = match tab_view {
        Some(t) => (t.main, t.bars, t.tiles, t.label_w),
        None => (view.main.clone(), view.bars.clone(), view.tiles.clone(), view.label_w),
    };
    let lazy = !a.settings.load_on_start;
    let port = a.paths.port;

    let b = a.ui.global::<Bridge>();
    b.set_load_frac(load_frac);
    b.set_load_text(load_text.as_str().into());
    b.set_status(key.into());
    b.set_status_tip(match key {
        "ready" => format!("The model is in VRAM and answers right away (port {port})."),
        "unloaded" => "The server is up with the model unloaded: VRAM is free, and the next request loads it (about 10 s).".into(),
        "starting" => if lazy && a.op != Some(Op::Restart) { "Starting the server; the model stays unloaded until a request needs it.".into() } else { "Starting the server and loading the model.".into() },
        "loading" => "Loading the model into VRAM.".into(),
        "stopping" => "Shutting the server down.".into(),
        "restarting" => "Stopping, then starting again.".into(),
        "unloading" => "Freeing VRAM; the server stays up.".into(),
        "testing" => "Measuring the model's speed with an 8K context. Your own context comes back after; apps wait meanwhile.".into(),
        "error" => a.error.as_ref().map(|e| e.1.clone()).unwrap_or_default(),
        _ if a.halted => "Keep offline is on: no app can start a model. Start, or More › Keep offline, turns it off.".into(),
        _ => "Not running. VRAM is free.".into(),
    }.into());
    b.set_subtitle(if a.paths.preset.is_empty() { "No model yet".into() } else { a.settings.model_label(&a.paths.preset).into() });
    b.set_subtitle_tip(format!("{}\n{} · port {port}\nClick to switch", a.settings.model_label(&a.paths.preset), a.paths.engine().name()).into());
    b.set_has_main(p_main.is_some());
    if let Some(m) = p_main {
        b.set_main_bar(m);
    }
    sync(&a.bars, p_bars);
    sync(&a.tiles, p_tiles);
    b.set_bar_label_w(p_label_w);
    let mut tabs = vec![];
    if svc.iter().any(|m| m.loaded) {
        tabs.push(PinInfo { key: "".into(), label: a.settings.model_label(&a.paths.preset).into(), on: a.server == Server::Ready });
        tabs.extend(svc.iter().filter(|m| m.loaded).map(|m| PinInfo { key: m.name.clone(), label: m.label.clone(), on: true }));
    }
    let (shown, more) = monitor::split_tabs(tabs, |t| t.key.to_string(), &a.mtab, 3);
    b.set_mtabs(ModelRc::new(VecModel::from(shown)));
    b.set_mtabs_more(ModelRc::new(VecModel::from(more)));
    b.set_mtab(a.mtab.clone().into());
    sync(&a.mini_stats, view.mini);
    b.set_mini_status(a.settings.mini_stats.iter().any(|k| k == "status"));
    b.set_opt_mini_widget(a.settings.mini_widget);
    b.set_opt_mini_shape(a.settings.mini_shape.clone().into());
    b.set_opt_mini_form(a.settings.mini_form.clone().into());
    b.set_opt_mini_logo(a.settings.mini_logo.clone().into());
    b.set_opt_mini_blur(a.settings.mini_on_blur);
    let mini_keys: Vec<PinInfo> = MINI_KEYS
        .iter()
        .filter(|(k, _)| a.settings.shows(k))
        .map(|(k, l)| PinInfo { key: (*k).into(), label: (*l).into(), on: a.settings.mini_stats.iter().any(|m| m == k) })
        .collect();
    sync(&a.mini_keys, mini_keys);
    set_buttons(&b, &a.settings);
    set_words(&b, &a.settings);
    // answering a request right now (Strata's and llama-server's own count)
    let working = key == "ready" && a.sample.metrics.as_ref().is_some_and(|m| m.running > 0);
    b.set_working(working);
    b.set_has_tailscale(share::tailscale_exe().is_some());
    b.set_opt_port(a.settings.strata_port.to_string().into());
    b.set_opt_share_tailnet(a.settings.share_tailnet);
    b.set_opt_share_lan(a.settings.share_lan);
    let port = share_port(a);
    b.set_share_tailnet_url(match (&a.tailnet_name, a.settings.tailnet_served.contains(&port)) {
        (Some(n), true) => format!("http://{n}:{port}/v1").into(),
        _ => "".into(),
    });
    b.set_share_lan_url(a.lan.as_ref().map(|l| l.url()).unwrap_or_default().into());
    b.set_share_error(a.share_error.clone().into());
    b.set_mini(a.mini);
    b.set_model(a.paths.preset.clone().into());
    let added = model_rows(a);
    let mut all = added.clone();
    sort_models(&mut all, &a.settings);
    keep_lists(&a.all_models, &mut all);
    let mut shown: Vec<ModelInfo> = all.iter().filter(|m| !m.hidden || m.name.as_str() == a.paths.preset).cloned().collect();
    keep_lists(&a.models, &mut shown);
    b.set_ctx_restart(shown.iter().any(|m| m.restart));
    // (the folders keep their order; the models in them are sorted)
    let listed: Vec<ModelInfo> = added.into_iter().filter(|m| !m.hidden || m.name.as_str() == a.paths.preset).collect();
    let (groups, cur) = model_groups(&listed, &a.paths.preset, &a.settings.menu_folders, &menu_homes(a));
    if b.get_model_groups().iter().ne(groups.iter().cloned()) {
        b.set_model_groups(ModelRc::new(VecModel::from(groups)));
    }
    b.set_current_group(cur.into());
    let pinned: Vec<ModelInfo> = a.settings.pinned_models.iter().filter_map(|p| shown.iter().find(|m| m.name.as_str() == p.as_str()).cloned()).collect();
    if b.get_pinned_models().iter().ne(pinned.iter().cloned()) {
        b.set_pinned_models(ModelRc::new(VecModel::from(pinned)));
    }
    sync(&a.models, shown);
    let chips: Vec<PinInfo> = svc.iter().filter(|m| m.loaded).map(|m| PinInfo { key: m.name.clone(), label: m.label.clone(), on: true }).collect();
    sync(&a.gpu_chips, chips);
    b.set_gateway_url(gateway_url().into());
    b.set_opt_mcp(a.settings.mcp_enabled);
    b.set_opt_mcp_images(a.settings.mcp_images.clone().into());
    b.set_opt_hold(a.settings.hold_secs as i32);
    b.set_opt_default_back(a.settings.default_back_min as i32);
    let default = text_models(a).into_iter().map(|m| m.id).find(|id| a.settings.is_default(id)).unwrap_or_default();
    b.set_default_standby(!Engine::of(&default).ends());
    b.set_opt_default_rest(match a.settings.rest(&default) { Rest::Ready => "ready", Rest::Standby => "standby", Rest::Offline => "offline" }.into());
    b.set_default_id(default.into());
    b.set_opt_model_sort_key(a.settings.model_sort.trim_start_matches('-').into());
    b.set_opt_model_sort_back(a.settings.model_sort.starts_with('-'));
    b.set_default_name(text_models(a).iter().find(|m| a.settings.is_default(&m.id)).map(|m| a.settings.model_label(&m.id)).unwrap_or_default().into());
    b.set_opt_one_app(a.settings.one_app);
    b.set_opt_apps_ctx(a.settings.apps_ctx);
    b.set_opt_share_usage(a.settings.share_usage);
    b.set_app_test(a.app_test.0.as_str().into());
    b.set_app_state(a.app_test.1);
    b.set_app_start(a.app_start.display().to_string().into());
    // another app wants the GPU and waits: say so, with a way to let it in
    let w = gateway::hub().and_then(|h| h.waiting().into_iter().next());
    b.set_wait_n(w.as_ref().map(|w| w.n.to_string()).unwrap_or_default().into());
    b.set_wait_text(w.map(|w| format!("{} is waiting for {}", w.app, a.settings.model_label(&w.model))).unwrap_or_default().into());
    b.set_wait_for(gateway::hub().and_then(|h| h.waiting().into_iter().next()).map(|w| format!("{} is still using the GPU", w.waits_for.join(" and "))).unwrap_or_default().into());
    b.set_halted(a.halted);
    b.set_output_dir(a.settings.output_dir.display().to_string().into());
    // every model Claude could be offered, three to a row
    let picks: Vec<PinInfo> = all
        .iter()
        .chain(svc.iter().filter(|m| m.installed))
        .map(|m| PinInfo { key: m.name.clone(), label: m.label.clone(), on: a.settings.mcp_models.iter().any(|x| x.as_str() == m.name.as_str()) })
        .collect();
    let rows: Vec<PinRow> = picks.chunks(3).map(|c| PinRow { items: ModelRc::new(VecModel::from(c.to_vec())) }).collect();
    let sig = format!("{:?}", picks.iter().map(|p| (p.key.to_string(), p.label.to_string(), p.on)).collect::<Vec<_>>());
    if sig != a.mcp_key {
        a.mcp_key = sig;
        b.set_mcp_rows(ModelRc::new(VecModel::from(rows)));
    }
    let voices: Vec<PinInfo> = svc.iter().filter(|m| m.kind == "voice" && m.installed)
        .map(|m| PinInfo { key: m.name.clone(), label: m.label.clone(), on: a.settings.default_voice.as_str() == m.name.as_str() })
        .collect();
    sync(&a.voice_models, voices);
    b.set_claude_mcp(claude_has_mcp());
    b.set_claude_installed(claude_config().parent().map(files::is_dir).unwrap_or(false));
    let current = all.iter().find(|m| m.name.as_str() == a.paths.preset).cloned().unwrap_or_default();
    if b.get_cur_info() != current {
        b.set_cur_info(current);
    }
    let pick = |b: &Bridge| {
        let sel = b.get_model_sel();
        match all.iter().chain(svc.iter()).find(|m| m.name == sel) {
            Some(m) => {
                if b.get_sel_info() != *m {
                    b.set_sel_info(m.clone());
                }
            }
            None if !sel.is_empty() => b.set_model_sel("".into()),
            None => {}
        }
    };
    pick(&b);
    if let Some(w) = &a.full {
        pick(&w.global::<Bridge>());
    }
    b.set_ext_llama(a.settings.ext("llama"));
    b.set_ext_basalt(a.settings.ext("basalt"));
    if a.settings.ext("basalt") {
        let d = &a.settings.basalt_dir;
        let here = files::is_file(&basalt::exe(d));
        b.set_has_basalt(here);
        b.set_basalt_dir(d.display().to_string().into());
        b.set_basalt_lacks(if here { basalt_lacks(d) } else { "" }.into());
    }
    b.set_ext_gateway(a.settings.ext("gateway"));
    b.set_ext_services(a.settings.ext("services"));
    b.set_ext_mcp(a.settings.ext("mcp"));
    b.set_ext_sharing(a.settings.ext("sharing"));
    set_two(a, &b);
    b.set_ext_folders(a.settings.ext("folders"));
    b.set_ext_hotspot(a.settings.ext("hotspot"));
    let (line, state) = tempget::view();
    b.set_ext_cputemp(a.settings.ext("cputemp") && matches!(state, "here" | "builtin"));
    b.set_cputemp_line(line.into());
    b.set_cputemp_plain(tempget::plain());
    b.set_card_gb(a.sample.gpu.map(|g| g.total).unwrap_or(0.0) as f32);
    b.set_cputemp_state(state.into());
    let jan = a.jan_dir.clone();
    b.set_model_folders(ModelRc::new(VecModel::from(
        a.settings
            .model_folders
            .iter()
            .map(|d| {
                let key = d.display().to_string();
                let n = a.settings.llama_models.iter().filter(|m| m.source == key).count();
                let is_jan = jan.as_ref() == Some(d);
                PackInfo {
                    file: key.clone().into(),
                    id: key.clone().into(),
                    label: if is_jan { "Jan".into() } else { d.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| key.clone()).into() },
                    detail: format!("{n} model{} · {key}", if n == 1 { "" } else { "s" }).into(),
                    on: files::is_dir(d),
                    error: if files::is_dir(d) { "".into() } else { "Folder not found".into() },
                    image: 0,
                }
            })
            .collect::<Vec<_>>(),
    )));
    b.set_jan_dir(jan.filter(|j| !a.settings.model_folders.contains(j)).map(|j| j.display().to_string()).unwrap_or_default().into());
    b.set_packs_dir(a.settings.packs_dir.display().to_string().into());
    let found = files::packs(&a.settings.packs_dir);
    // several image apps: which one is used when a request doesn't say
    let images: Vec<String> = found.iter().filter_map(|p| p.service.as_ref()).filter(|v| v.kind == "image" && v.available()).map(|v| v.id.clone()).collect();
    let first = images.iter().find(|i| **i == a.settings.default_image).or(images.first()).cloned().unwrap_or_default();
    let packs: Vec<PackInfo> = found
        .iter()
        .cloned()
        .map(|p| {
            let v = p.parsed.as_ref();
            PackInfo {
                file: p.file.display().to_string().into(),
                id: v.map(|v| v.id.clone()).unwrap_or_default().into(),
                label: v.map(|v| if v.label.is_empty() { v.id.clone() } else { v.label.clone() })
                    .unwrap_or_else(|| p.file.file_name().unwrap_or_default().to_string_lossy().to_string()).into(),
                detail: v.map(|v| {
                    let installed = if v.available() { "" } else { " · not installed" };
                    format!("{}{installed}", if v.description.is_empty() { format!("{} · {}", v.kind, v.backend) } else { v.description.clone() })
                }).unwrap_or_default().into(),
                on: p.on,
                image: match v { Some(v) if images.len() > 1 && images.contains(&v.id) => if v.id == first { 2 } else { 1 }, _ => 0 },
                error: p.error.into(),
            }
        })
        .collect();
    if format!("{packs:?}") != a.packs_key {
        a.packs_key = format!("{packs:?}");
        b.set_packs(ModelRc::new(VecModel::from(packs)));
    }
    sync(&a.all_models, all);
    sync(&a.services, svc);
    b.set_side_left(side_left(a));
    if !a.ui.get_side_open() {
        b.set_quick_left(quick_left(a));
    }
    let cfg = format!("{:?}{}{}{}{}", a.settings.items, a.settings.bar_style, a.settings.small_style, a.settings.ext("hotspot"), a.settings.bar_split);
    if cfg != a.panel_cfg {
        panel_settings(&b, &a.settings);
        a.panel_cfg = cfg;
    }
    if let Some((title, text)) = &a.error {
        b.set_error_title(title.into());
        b.set_error_text(text.into());
    }
    if a.full.is_some() {
        let rows = welcome_rows(a);
        if b.get_places().iter().ne(rows.iter().cloned()) {
            b.set_places(ModelRc::new(VecModel::from(rows)));
        }
        b.set_looking(a.welcome.looking);
        b.set_setup_done(a.settings.setup_done);
    }
    b.set_opencode(files::is_file(&a.paths.opencode));
    b.set_has_chat(files::is_file(&a.paths.chat));
    b.set_opt_ollama(a.settings.as_ollama());
    let rows = addon_rows(a);
    if b.get_addon_rows().iter().ne(rows.iter().cloned()) {
        b.set_addon_rows(ModelRc::new(VecModel::from(rows)));
    }
    let running = a.op == Some(Op::Test) || !a.tests.queue.is_empty();
    b.set_tests_running(running);
    b.set_tests_picked(a.tests.picked.len() as i32);
    b.set_tests_note(if !running {
        String::new()
    } else if !a.tests.waiting.is_empty() {
        format!("{} of {} done. Waiting: {}", a.tests.done, a.tests.total, a.tests.waiting)
    } else {
        format!("Testing {} of {}: {}", (a.tests.done + 1).min(a.tests.total), a.tests.total, a.settings.model_label(&a.testing))
    }.into());
    let (open, taken) = gateway::hub().map(|h| h.ollama_state()).unwrap_or_default();
    b.set_ollama_note(if open {
        "Also at http://127.0.0.1:11434, where apps look for Ollama".into()
    } else if taken {
        "Port 11434 is taken: is Ollama itself running?".into()
    } else {
        "Off: apps that only know Ollama won't find the models".into()
    });
    b.set_ollama_taken(taken);
    b.set_opt_opencode(a.settings.open_opencode_after_start);
    b.set_opt_notify(a.settings.notifications);
    let autostart = config::autostart_enabled();
    b.set_opt_autostart(autostart);
    {
        let (line, button, ready) = update::card();
        b.set_update_line(line.into());
        b.set_update_button(button.into());
        b.set_update_ready(ready);
    }
    b.set_opt_signin(a.settings.start_qwen_at_signin);
    b.set_opt_load_on_start(a.settings.load_on_start);
    b.set_has_llama(files::is_file(&llama::server_exe(&a.settings.llama_dir)));
    b.set_llama_dir(a.settings.llama_dir.display().to_string().into());
    b.set_opt_thinking(a.settings.thinking.clone().unwrap_or_default().into());
    b.set_opt_thinkcap(a.settings.thinking_cap as i32);
    b.set_opt_idle(a.settings.idle_unload_min.unwrap_or_else(|| strata::idle_unload_min(&a.paths.launch_cfg)) as i32);
    b.set_opt_close_on_blur(a.settings.close_on_blur);
    b.set_opt_movable(a.settings.movable);
    b.set_opt_has_position(a.settings.panel_pos.is_some());
    b.set_opt_icon_style(a.settings.icon_style.clone().into());
    b.set_opt_pie_metric(a.settings.pie_metric.clone().into());
    b.set_opt_memory_alert(a.settings.memory_alert);
    b.set_opt_memory_pct(a.settings.memory_alert_pct as i32);
    b.set_opt_slowdown_alert(a.settings.slowdown_alert);
    b.set_about_preset(a.paths.preset.clone().into());
    b.set_about_server(format!("http://127.0.0.1:{port}").into());
    b.set_about_strata(a.paths.strata.display().to_string().into());
    b.set_app_dir(a.paths.settings.parent().map(|p| p.display().to_string()).unwrap_or_default().into());

    // tray icon
    let icon_status = match key {
        "ready" => "ready",
        "unloaded" => "idle",
        "error" => "error",
        "down" => "down",
        _ => "busy",
    };
    let fraction = match a.settings.pie_metric.as_str() {
        "ram" => view.ram,
        "context" => view.context,
        _ => view.vram,
    }
    .unwrap_or(0.0);
    let style = icons::Style::parse(&a.settings.icon_style);
    let icon_key = match style {
        icons::Style::Dot => format!("dot-{icon_status}"),
        icons::Style::Color => format!("color-{icon_status}"),
        icons::Style::Pie => format!("pie-{icon_status}-{}", (fraction * 24.0).round() as i32),
    };
    let preview_key = format!("{icon_status}-{}", (fraction * 24.0).round() as i32);
    if preview_key != a.preview_key {
        b.set_preview_color(icons::preview(icons::Style::Color, icon_status, fraction));
        b.set_preview_pie(icons::preview(icons::Style::Pie, icon_status, fraction));
        a.preview_key = preview_key;
    }
    let word = |s: &str| a.settings.status_word(s);
    let label = match key {
        "ready" if working => word("working"),
        "ready" | "unloaded" => word(key),
        "loading" => format!("{}…", word("loading")),
        "starting" => "Starting…".into(),
        "stopping" => "Stopping…".into(),
        "restarting" => "Restarting…".into(),
        "unloading" => "Unloading…".into(),
        "testing" => "Testing speed…".into(),
        "error" => "Failed".into(),
        _ if a.halted => "Disabled".into(),
        _ => word("down"),
    };
    let mut tip = if load_text.is_empty() { format!("QwkTray · {label}") } else { format!("QwkTray · {label} {load_text}") };
    if let Some(g) = a.sample.gpu.filter(|g| g.total > 0.0) {
        tip += &format!("\nVRAM {:.1}/{:.0} GB · RAM {:.0}/{:.0} GB", g.used, g.total, a.sample.ram.used, a.sample.ram.total);
    }
    a.tray.set(
        &icon_key,
        |size| match style {
            icons::Style::Dot => tray::icon(icon_status, size),
            _ => {
                let (px, rgba) = icons::draw(style, icon_status, fraction, size);
                icons::hicon(px, &rgba)
            }
        },
        &tip,
    );
    let busy = a.op.is_some();
    a.tray.set_menu(tray::MenuState {
        label: format!("QwkTray · {label}"),
        down: matches!(key, "down" | "error") || (!live && !busy),
        ready: key == "ready",
        unloaded: key == "unloaded",
        busy,
        autostart,
        opencode: files::is_file(&a.paths.opencode),
        chat: files::is_file(&a.paths.chat),
        sharing: (a.settings.ext("two") && a.settings.two_lend && gateway::hub().is_some_and(|h| h.two_paired())).then_some(a.settings.two_paused),
    });
    a.fast.store(a.visible || busy || key == "loading" || a.full.is_some(), Ordering::Relaxed);
    if a.full.is_some() {
        fill_editor(a);
    }
    if let Some(w) = &a.full {
        set_guide(&w.global::<Bridge>(), &gateway_url());
    }
    if a.list_on {
        if let Some(w) = &a.list {
            mirror(&a.ui.global::<Bridge>(), &w.global::<Bridge>());
        }
    }
    // the full settings window shows the same state
    if let Some(w) = &a.full {
        mirror(&a.ui.global::<Bridge>(), &w.global::<Bridge>());
    }
}

/// A new port for Strata. Refused when something else has it; with Qwen running, it moves there now.
fn set_port(a: &mut App, value: &str) {
    let target = match value.trim().parse::<u16>() {
        Ok(p) if p >= 1024 => p,
        _ => {
            toast(a, "Pick a port from 1024 to 65535");
            return;
        }
    };
    if target == a.settings.strata_port {
        return;
    }
    if a.op.is_some() {
        toast(a, "Wait for the current step to finish");
        return;
    }
    if a.settings.llama_models.iter().any(|m| m.port == target) || a.settings.basalt_models.iter().any(|m| m.port == target) {
        toast(a, &format!("Another model uses port {target}"));
        return;
    }
    if std::net::TcpListener::bind(("127.0.0.1", target)).is_err() {
        toast(a, &format!("Port {target} is taken by another program"));
        return;
    }
    let old = (a.paths.preset.clone(), a.paths.port);
    a.settings.strata_port = target;
    a.settings.save(&a.paths.settings);
    log(&format!("Strata port: {} -> {target}", old.1));
    if a.paths.own.is_some() {
        toast(a, &format!("Strata models use port {target} from now on"));
        refresh(a);
        return;
    }
    let p = a.paths.preset.clone();
    a.paths.use_model(&p, &a.settings);
    a.port.store(a.paths.port, Ordering::Relaxed);
    if a.server != Server::Down && old.1 != a.paths.port {
        // move it: stop on the old port, start on the new one
        a.switch_from = Some(old);
        begin(a, Op::Switch);
    } else {
        toast(a, &format!("Strata starts on port {} from now on", a.paths.port));
    }
    sync_sharing(a);
}

/// Make sharing match the settings for the model in use: the LAN forwarder here, Tailscale's forwarding in the background.
fn sync_sharing(a: &mut App) {
    // the gateway when it runs (every model, voice and images too), else the text model's own port
    let port = share_port(a);
    // LAN
    let sharing = a.settings.ext("sharing");
    let want_lan = (sharing && a.settings.share_lan).then(share::lan_ip).flatten();
    if sharing && a.settings.share_lan && want_lan.is_none() {
        a.share_error = "No local network address (on a VPN or offline?)".into();
    }
    if a.lan.as_ref().map(|l| (l.ip, l.port)) != want_lan.map(|ip| (ip, port)) {
        a.lan = None;
        if let Some(ip) = want_lan {
            match share::Lan::start(ip, port, port) {
                Ok(l) => {
                    log(&format!("sharing on the network: {}", l.url()));
                    a.share_error.clear();
                    a.lan = Some(l);
                }
                Err(e) => {
                    a.share_error = format!("Couldn't listen on {ip}:{port}: {e}");
                    log(&a.share_error);
                }
            }
        }
    }
    // tailnet: forward this port, take back the ones from before
    let want: Vec<u16> = if sharing && a.settings.share_tailnet { vec![port] } else { vec![] };
    if want == a.settings.tailnet_served || a.sharing_busy {
        if !want.is_empty() && a.tailnet_name.is_none() && !a.sharing_busy {
            a.sharing_busy = true;
            std::thread::spawn(|| {
                let name = share::tailnet_name();
                later(move |a| {
                    a.sharing_busy = false;
                    a.tailnet_name = name;
                    refresh(a);
                });
            });
        }
        refresh(a);
        return;
    }
    a.sharing_busy = true;
    let had = a.settings.tailnet_served.clone();
    std::thread::spawn(move || {
        let mut served: Vec<u16> = had.clone();
        let mut err = String::new();
        for p in had.iter().filter(|p| !want.contains(p)) {
            match share::serve_off(*p) {
                Ok(()) => served.retain(|x| x != p),
                Err(e) => err = format!("Tailscale: {e}"),
            }
        }
        for p in want.iter().filter(|p| !had.contains(p)) {
            match share::serve_on(*p) {
                Ok(()) => served.push(*p),
                Err(e) => err = format!("Tailscale: {e}"),
            }
        }
        let name = if want.is_empty() { None } else { share::tailnet_name() };
        later(move |a| {
            a.sharing_busy = false;
            log(&format!("tailnet sharing: ports {served:?}{}", if err.is_empty() { String::new() } else { format!(" ({err})") }));
            a.settings.tailnet_served = served;
            a.settings.save(&a.paths.settings);
            if name.is_some() {
                a.tailnet_name = name;
            }
            if !err.is_empty() {
                a.share_error = err;
            } else if a.lan.is_some() || !a.settings.share_lan {
                a.share_error.clear();
            }
            sync_sharing(a); // in case the settings changed meanwhile
        });
    });
    refresh(a);
}

/// Multi-device sharing, in Settings and on the panel.
fn set_two(a: &App, b: &Bridge) {
    let on = a.settings.ext("two");
    b.set_ext_two(on);
    if !on {
        return;
    }
    let v = gateway::hub().map(|h| h.two_view()).unwrap_or_default();
    b.set_two_paired(v.paired);
    b.set_two_ok(v.reachable);
    b.set_two_free(v.free);
    b.set_two_name(v.name.into());
    b.set_two_line(v.line.into());
    b.set_two_detail(v.detail.into());
    b.set_two_models(if v.reachable && a.settings.two_use { format!("{} on both PCs, {} only there", match v.shared { 1 => "1 model".into(), n => format!("{n} models") }, v.more) } else { String::new() }.into());
    b.set_two_out(v.out.into());
    b.set_two_guest(v.guest.into());
    b.set_two_code(v.code.into());
    b.set_two_code_mins(v.code_mins as i32);
    b.set_two_addr(if v.addrs.is_empty() { "looking…".into() } else { v.addrs.join(" or ") }.into());
    b.set_two_msg(if a.two_msg.is_empty() { v.error } else { a.two_msg.clone() }.into());
    b.set_two_joining(a.two_joining);
    b.set_two_lend(a.settings.two_lend);
    b.set_two_use(a.settings.two_use);
    b.set_two_lan(a.settings.two_lan);
    b.set_two_turns(a.settings.two_turns());
    b.set_two_quiet(a.settings.two_quiet_min as i32);
    b.set_two_send(a.settings.two_send.as_str().into());
    b.set_two_keep(a.settings.two_keep);
    b.set_two_wait(a.settings.two_wait);
    b.set_two_fallback(a.settings.two_fallback);
    b.set_two_paused(a.settings.two_paused);
    let list = shared_models(a);
    b.set_two_share(match (&a.settings.two_only, list.iter().filter(|m| m.on).count()) {
        (None, _) => "all",
        (_, 0) => "none",
        _ => "some",
    }.into());
    b.set_two_share_line(match (&a.settings.two_only, list.iter().filter(|m| m.on).count()) {
        (None, _) => "All, and any you add later".into(),
        (_, 0) => "None: it can't use this PC".to_string(),
        (_, n) => format!("{n} of {}. New ones stay off", list.len()),
    }.into());
    if b.get_two_list().iter().ne(list.iter().cloned()) {
        b.set_two_list(ModelRc::new(VecModel::from(list)));
    }
    b.set_two_tailnet(a.settings.two_tailnet);
}

/// Every model here, and whether the other PC may use it.
fn shared_models(a: &App) -> Vec<PinInfo> {
    let s = &a.settings;
    let text = text_models(a).into_iter().map(|m| m.id);
    let ids = text.chain(s.services.iter().map(|v| v.id.clone()));
    ids.map(|id| PinInfo { label: s.model_label(&id).into(), on: s.two_shares(&id), key: id.into() }).collect()
}

/// The card is this PC's alone until sharing goes on: the other PC's answer stops, and its model is unloaded.
fn pause_sharing(a: &mut App, on: bool) {
    a.settings.two_paused = on;
    a.settings.save(&a.paths.settings);
    log(&format!("multi-device sharing: {}", if on { "paused" } else { "going on" }));
    if let Some(h) = gateway::hub() {
        h.set_settings(&a.settings);
        if on {
            h.free_from_guest();
        }
    }
    toast(a, if on { "Paused: the other PC can't use your card" } else { "The other PC can use your card again" });
    refresh(a);
}

/// Have Tailscale pass the multi-device sharing port on while it's needed, and not a moment longer.
fn sync_two(a: &mut App) {
    let want = (a.settings.two_tailnet && gateway::hub().is_some_and(|h| h.two_listens()) && share::tailscale_exe().is_some()).then_some(a.settings.two_port);
    let had = a.settings.two_served;
    if want == had || a.two_busy || a.two_failed.is_some_and(|t| t.elapsed() < Duration::from_secs(600)) {
        return;
    }
    a.two_busy = true;
    std::thread::spawn(move || {
        let r = had.map_or(Ok(()), share::pass_off).and_then(|_| want.map_or(Ok(()), share::pass_on));
        later(move |a| {
            a.two_busy = false;
            match r {
                Ok(()) => {
                    log(&format!("multi-device sharing: Tailscale {}", if want.is_some() { "passes the port on" } else { "no longer passes the port on" }));
                    a.settings.two_served = want;
                    a.settings.save(&a.paths.settings);
                    a.two_failed = None;
                }
                Err(e) => {
                    log(&format!("multi-device sharing: Tailscale: {e}"));
                    a.two_failed = Some(Instant::now());
                }
            }
        });
    });
}

/// The bottom buttons, the choices in Settings › Panel, and which actions the ☰ menu still needs.
fn set_buttons(b: &Bridge, s: &Settings) {
    let label = |k: &str| -> String { BUTTON_KEYS.iter().find(|(key, _)| *key == k).map(|(_, l)| l.to_string()).unwrap_or_else(|| k.to_string()) };
    let chosen: Vec<PinInfo> = s.buttons.iter().filter(|k| BUTTON_KEYS.iter().any(|(key, _)| key == k)).take(2)
        .map(|k| PinInfo { key: k.as_str().into(), label: label(k).into(), on: true }).collect();
    let has = |k: &str| chosen.iter().any(|p| p.key == k);
    b.set_menu_web(!has("web"));
    b.set_menu_chat(!has("chat"));
    b.set_menu_opencode(!has("opencode"));
    b.set_menu_copy(!has("copy"));
    b.set_menu_logs(!has("logs"));
    let keys: Vec<PinInfo> = BUTTON_KEYS.iter().map(|(k, l)| PinInfo { key: (*k).into(), label: (*l).into(), on: has(k) }).collect();
    if b.get_button_keys().iter().ne(keys.iter().cloned()) {
        b.set_button_keys(ModelRc::new(VecModel::from(keys)));
    }
    if b.get_buttons().iter().ne(chosen.iter().cloned()) {
        b.set_buttons(ModelRc::new(VecModel::from(chosen)));
    }
}

/// Every model the tray can run: Strata's presets, then the llama.cpp GGUFs and the Basalt models (the one in use first if Strata no longer lists it).
fn model_rows(a: &App) -> Vec<ModelInfo> {
    let s = &a.settings;
    let est = text_models(a);
    let row = |id: &str, detail: String, ctx: u32, moe: bool, path: String, vram_est: String| ModelInfo {
        kind: "text".into(),
        external: false,
        start_file: "".into(),
        policy: s.policy.get(id).cloned().unwrap_or_else(|| "auto".into()).into(),
        large: est.iter().find(|m| m.id == id).map(|m| m.large).unwrap_or(true),
        idle: -1,
        loaded: id == a.paths.preset && a.server == Server::Ready,
        installed: true,
        experts: -1,
        vram: est.iter().find(|m| m.id == id).map(|m| format!("~{:.0} GB VRAM", m.vram)).unwrap_or_default().into(),
        senses: 0, senses_ram: false, senses_title: "".into(), senses_note: "".into(), tested: "".into(), tested_note: "".into(), tested_now: "".into(), testing: false, picked: false, queued: false, failed: "".into(), of_best: 0.0, sees: false, hears: false, tools: false, thinks: false, loading: false, slowed: false, cpu: false,
        vram_est: vram_est.into(),
        short: "".into(),
        mem_tip: "".into(),
        need: "".into(),
        ctx_choices: ModelRc::default(),
        setups: ModelRc::default(),
        max_ctx: 0,
        mem_base: 0.0, kv_full: 0.0, kv_swa: 0.0, kv_window: 0, layer_gb: 0.0, app_ctx: "".into(),
        default_ctx: 0,
        layers: 0,
        moe_layers: 0,
        moe_suggest: -1,
        group: Engine::of(id).name().into(),
        pinned: s.pinned_models.iter().any(|p| p == id),
        name: id.into(),
        label: s.model_label(id).into(),
        custom: s.model_names.get(id).is_some_and(|n| !n.trim().is_empty()),
        detail: detail.into(),
        hidden: s.hidden_models.iter().any(|h| h == id),
        llama: Engine::of(id) == Engine::Llama,
        basalt: Default::default(),
        ctx: ctx as i32,
        moe,
        path: path.into(),
        restart: a.restart_hint.as_deref() == Some(id) && id == a.paths.preset && a.server != Server::Down,
    };
    let k = |c: u32| if c > 0 { format!(" · {}", ctx_label(c)) } else { String::new() };
    let mut rows: Vec<ModelInfo> = a
        .presets
        .iter()
        .map(|p| {
            let ctx = s.model_ctx.get(&p.name).copied().or(p.ctx).unwrap_or(0);
            let cache = strata_cache_gb(&p.name, ctx).map(|g| format!("~{g:.1} GB")).unwrap_or_default();
            let mut r = row(&p.name, format!("Strata · {}{}", p.detail, k(ctx)), ctx, false, String::new(), cache);
            r.short = [ctx_label_or(ctx), "Strata".into(), p.detail.clone()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ").into();
            r.mem_tip = strata_cost(&p.name, ctx).unwrap_or_default().into();
            r.need = strata_need(&p.name, ctx).map(need_text).unwrap_or_default().into();
            let max = strata_model(&p.name).and_then(|(f, _)| gguf::layout_cached(&f)).map(|l| l.max_ctx).unwrap_or(0);
            r.max_ctx = max.min(i32::MAX as u64) as i32;
            if let (Some((file, kv)), Some((model, table))) = (strata_model(&p.name), strata_sizes(&p.name)) {
                if let Some(l) = gguf::layout_cached(&file) {
                    ctx_costs(&mut r, model + table, &l, kv);
                }
            }
            r.path = strata_model(&p.name).map(|(f, _)| f.display().to_string()).unwrap_or_default().into();
            r.default_ctx = if max > 0 { max.min(STRATA_DEFAULT_CTX) as i32 } else { STRATA_DEFAULT_CTX as i32 };
            r.ctx_choices = ModelRc::new(VecModel::from(ctx_choices(max, ctx, |c| strata_cache_gb(&p.name, c))));
            r
        })
        .collect();
    rows.extend(s.llama_shown().map(|m| {
        let id = format!("{LLAMA_PREFIX}{}", m.name);
        let from = if m.source.is_empty() {
            String::new()
        } else if a.jan_dir.as_ref().is_some_and(|j| j.display().to_string() == m.source) {
            " · from Jan".to_string()
        } else {
            format!(" · from {}", std::path::Path::new(&m.source).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default())
        };
        let moe = match (m.cpu_moe, m.cpu_moe_layers) {
            (false, _) => String::new(),
            (true, 0) => " · experts in RAM".to_string(),
            (true, n) => format!(" · {n} layers' experts in RAM"),
        };
        let detail = format!("llama.cpp{}{moe}{from}", k(m.ctx));
        let vram_est = format!("~{:.1} GB", llama_vram_est(m, m.ctx));
        let mut r = row(&id, detail, m.ctx, m.cpu_moe, m.gguf.display().to_string(), vram_est);
        let experts = match (m.cpu_moe, m.cpu_moe_layers) {
            (false, _) => String::new(),
            (true, 0) => "experts in RAM".into(),
            (true, n) => format!("{n} expert layers in RAM"),
        };
        r.short = [ctx_label_or(m.ctx), "llama.cpp".into(), experts].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ").into();
        r.mem_tip = llama_cost(m, m.ctx).unwrap_or_default().into();
        r.need = llama_need(m).map(need_text).unwrap_or_default().into();
        let max = gguf::layout_cached(&m.gguf).map(|l| l.max_ctx).unwrap_or(0);
        r.max_ctx = max.min(i32::MAX as u64) as i32;
        if let (Some(l), Some((_, kv, _, _)), Some(all)) = (gguf::layout_cached(&m.gguf), llama_vram_parts(m, m.ctx), llama_vram_at(m, m.ctx)) {
            // (its type and the share of layers on the GPU are in `kv` already)
            let plain = gib(l.kv_bytes(m.ctx));
            ctx_costs(&mut r, all - kv, &l, if plain > 0.0 { kv / plain } else { 1.0 });
            r.layer_gb = (gib(l.expert_bytes.iter().sum()) / l.layers.max(1) as f64) as f32;
        }
        r.default_ctx = r.max_ctx; // llama-server with no -c: what the model was trained for
        r.ctx_choices = ModelRc::new(VecModel::from(ctx_choices(max, m.ctx, |c| llama_vram_at(m, c))));
        r.group = folder_group(a, &m.source).into();
        if let Some((layers, suggest)) = moe_suggest(a, m) {
            r.layers = layers as i32;
            r.moe_suggest = suggest as i32;
        }
        r.moe_layers = m.cpu_moe_layers as i32;
        if let Some((file, on)) = m.senses() {
            let hears = gguf::abilities(&m.gguf, Some(&file)).is_some_and(|c| c.hears);
            r.senses = if on { 1 } else { 2 };
            r.senses_ram = m.senses_in_ram();
            r.senses_title = if hears { "Pictures and sound" } else { "Pictures" }.into();
            r.senses_note = match files::len(&file) {
                Some(b) if on => format!("Takes about {:.1} GB{}", gib(b), if r.senses_ram { " of RAM" } else { "" }),
                Some(b) => format!("Off, which saves about {:.1} GB", gib(b)),
                None => format!("Its file is missing: {}", file.display()),
            }
            .into();
        }
        r
    }));
    rows.extend(s.basalt_shown().map(|m| {
        let id = format!("{BASALT_PREFIX}{}", m.name);
        let f = basalt::facts(&m.file);
        let mut r = row(&id, format!("Basalt{}", k(m.ctx)), m.ctx, false, m.file.display().to_string(), String::new());
        r.short = [ctx_label_or(m.ctx), "Basalt".into()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ").into();
        r.basalt.on = true;
        r.basalt.compact = m.kv == "compact";
        r.basalt.other_kv = if matches!(m.kv.as_str(), "" | "compact") { "".into() } else { m.kv.as_str().into() };
        r.basalt.drafter = m.drafter.as_str().into();
        if let Some(f) = f {
            let kv = |c: u32| gib(f.layout.kv_bytes(c)) * basalt::kv_share(&m.kv);
            let known = f.layout.kv_full_per_token > 0;
            r.need = basalt_need(m, &f).map(need_text).unwrap_or_default().into();
            r.max_ctx = f.layout.max_ctx.min(i32::MAX as u64) as i32;
            r.default_ctx = 8192; // Basalt with no max-context
            if known {
                ctx_costs(&mut r, gib(f.model + if m.vision { f.vision } else { 0 }), &f.layout, basalt::kv_share(&m.kv));
                r.vram_est = format!("~{:.1} GB", kv(m.ctx)).into();
            }
            r.ctx_choices = ModelRc::new(VecModel::from(ctx_choices(f.layout.max_ctx, m.ctx, |c| known.then(|| kv(c)))));
            if f.drafters.len() > 1 {
                let names = [("", "Automatic"), ("dmtp", "Both"), ("dflash2", "DFlash 2"), ("mtp", "MTP")];
                r.basalt.drafters = ModelRc::new(VecModel::from(names.iter().filter(|(d, _)| d.is_empty() || f.drafters.contains(d))
                    .map(|(d, n)| Choice { key: (*d).into(), label: (*n).into() }).collect::<Vec<_>>()));
            }
            if f.vision > 0 {
                r.senses = if m.vision { 1 } else { 2 };
                r.senses_title = "Pictures".into();
                r.senses_note = if m.vision { format!("Takes about {:.1} GB", gib(f.vision)) } else { format!("Off, which saves about {:.1} GB", gib(f.vision)) }.into();
            }
        }
        r
    }));
    if !a.paths.preset.is_empty() && !rows.iter().any(|m| m.name.as_str() == a.paths.preset) {
        let ctx = s.model_ctx.get(&a.paths.preset).copied().unwrap_or(0);
        rows.insert(0, row(&a.paths.preset, a.paths.engine().name().into(), ctx, false, String::new(), String::new()));
    }
    let best = rows.iter().filter_map(|r| s.speed_tests.get(r.name.as_str())).map(|t| t.tok_s).fold(1.0, f64::max);
    for r in &mut rows {
        let id = r.name.to_string();
        if let Some((_, c, app)) = a.app_ctx.as_ref().filter(|c| c.0 == id) {
            r.app_ctx = format!("{app} has it running with {} for now", ctx_label(*c)).into();
            r.detail = format!("{} · now {} for {app}", r.detail, ctx_label(*c)).into();
        }
        if s.is_default(&id) {
            r.short = ["Default", r.short.as_str()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ").into();
            r.detail = format!("Default · {}", r.detail).into();
        }
        r.testing = a.op == Some(Op::Test) && a.testing == id;
        let can = abilities(s, &id);
        (r.sees, r.hears, r.tools, r.thinks) = (can.sees, can.hears, can.tools, can.thinks);
        r.picked = a.tests.picked.contains(&id);
        r.queued = a.tests.queue.contains(&id);
        r.failed = a.tests.failed.get(&id).cloned().unwrap_or_default().into();
        if let Some((t, fresh)) = tested(s, &id) {
            r.tested = format!("{:.0} tok/s", t.tok_s).into();
            r.of_best = (t.tok_s / best) as f32;
            r.tested_note = if fresh { format!("Measured {}", t.on) } else { "Its settings changed since: test again".into() }.into();
            if let Some(p) = a.speed.last().filter(|_| fresh && id == a.paths.preset && t.tok_s > 0.0) {
                let share = p.tok_s / t.tok_s;
                r.slowed = share < monitor::SLOWED;
                r.tested_now = format!("Last answer: {:.0} tok/s with {:.1}K tokens in use, {:.0}% of that", p.tok_s, p.ctx as f64 / 1000.0, share * 100.0).into();
            }
        }
        if let Some(list) = s.setups.get(&id) {
            let on = s.setup_name(&id, preset_ctx(a, &id));
            r.setups = ModelRc::new(VecModel::from(list.iter().map(|x| SetupRow {
                name: x.name.as_str().into(),
                detail: (setup_detail(x, r.layers) + if r.senses > 0 && !x.args.iter().any(|x| x == "--mmproj" || x == "-mm") { " · text only" } else { "" }).into(),
                on: on.as_deref() == Some(x.name.as_str()),
            }).collect::<Vec<_>>()));
            if let Some(n) = on {
                r.detail = format!("{n} · {}", r.detail).into();
                r.short = format!("{n} · {}", r.short).into();
            }
        }
        if let Some(f) = s.menu_folder_of.get(r.name.as_str()) {
            r.group = f.as_str().into();
        }
    }
    rows
}

/// The lists' order (`model_sort`): names from A, the rest from the largest; "-" turns it around. What isn't known
/// goes last either way.
fn sort_models(rows: &mut [ModelInfo], s: &Settings) {
    let back = s.model_sort.starts_with('-');
    let num = |m: &ModelInfo| -> f64 {
        match s.model_sort.trim_start_matches('-') {
            "size" => m.mem_base as f64,
            "context" => (if m.ctx > 0 { m.ctx } else { m.default_ctx }) as f64,
            _ => s.speed_tests.get(m.name.as_str()).map(|t| t.tok_s).unwrap_or(0.0),
        }
    };
    match s.model_sort.trim_start_matches('-') {
        "name" => rows.sort_by(|a, b| {
            let o = a.label.to_lowercase().cmp(&b.label.to_lowercase());
            if back { o.reverse() } else { o }
        }),
        "size" | "context" | "speed" => rows.sort_by(|a, b| {
            let (x, y) = (num(a), num(b));
            let o = y.total_cmp(&x);
            (x <= 0.0).cmp(&(y <= 0.0)).then(if back { o.reverse() } else { o })
        }),
        _ => {}
    }
}

/// "128K · 29 GPU layers · 26 expert layers in RAM".
fn setup_detail(x: &setups::Setup, layers: i32) -> String {
    let mut t = if x.ctx > 0 { ctx_label(x.ctx) } else { "its own context".to_string() };
    if let Some(n) = x.gpu_layers.filter(|n| (0..999).contains(n)) {
        t += &format!(" · {n} GPU layers");
    }
    if x.cpu_moe {
        let n = x.cpu_moe_layers as i32;
        t += &if n == 0 || (layers > 0 && n >= layers) { " · all experts in RAM".to_string() } else { format!(" · {n} expert layers in RAM") };
    }
    t
}

/// `basalt::lacks`, looked up again every half a minute at most: this runs on each refresh.
fn basalt_lacks(dir: &std::path::Path) -> &'static str {
    type Seen = Option<(PathBuf, Instant, &'static str)>;
    static SEEN: Mutex<Seen> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, l)) = seen.as_ref().filter(|(d, t, _)| d == dir && t.elapsed() < Duration::from_secs(30)) {
        return l;
    }
    let l = basalt::lacks(dir).unwrap_or("");
    *seen = Some((dir.to_path_buf(), Instant::now(), l));
    l
}

/// The folders models sit in when the user hasn't moved them: Strata, llama.cpp, and the model folders they came from.
fn menu_homes(a: &App) -> Vec<String> {
    let mut h = vec!["Strata".to_string()];
    for m in a.settings.llama_shown() {
        let g = folder_group(a, &m.source);
        if !h.contains(&g) {
            h.push(g);
        }
    }
    if a.settings.basalt_shown().next().is_some() {
        h.push(Engine::Basalt.name().into());
    }
    h
}

/// The folder a model sits in when the user hasn't moved it.
fn menu_home(a: &App, id: &str) -> String {
    match id.strip_prefix(LLAMA_PREFIX) {
        Some(name) => a.settings.llama_models.iter().find(|m| m.name == name).map(|m| folder_group(a, &m.source)).unwrap_or_else(|| "llama.cpp".into()),
        None => Engine::of(id).name().into(),
    }
}

/// The model menu's folders, in the order shown (the user's order, then any new ones).
fn menu_order(a: &App) -> Vec<String> {
    let all = model_rows(a);
    let shown: Vec<ModelInfo> = all.into_iter().filter(|m| !m.hidden || m.name.as_str() == a.paths.preset).collect();
    model_groups(&shown, &a.paths.preset, &a.settings.menu_folders, &menu_homes(a)).0.iter().map(|f| f.name.to_string()).collect()
}

/// The model menu's folder for a llama.cpp model: the model folder it came from (Jan's is "Jan"), else "llama.cpp".
fn folder_group(a: &App, source: &str) -> String {
    if source.is_empty() {
        "llama.cpp".into()
    } else if a.jan_dir.as_ref().is_some_and(|j| j.display().to_string() == source) {
        "Jan".into()
    } else {
        std::path::Path::new(source).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "llama.cpp".into())
    }
}

/// The model menu's folder edits: move a model ("id\nfolder"), add a folder (and move a model into it), rename
/// ("old\nnew"; a name in use merges the two), delete (its models go back to where they came from), move up / down.
fn menu_folders_edit(a: &mut App, kind: &str, value: &str) {
    let mut order = menu_order(a);
    match kind {
        "move" => {
            let (id, folder) = value.split_once('\n').unwrap_or((value, ""));
            let folder = folder.trim();
            if folder.is_empty() {
                return;
            }
            if menu_home(a, id) == folder {
                a.settings.menu_folder_of.remove(id);
            } else {
                a.settings.menu_folder_of.insert(id.to_string(), folder.to_string());
            }
            log(&format!("model menu: {id} -> {folder}"));
        }
        "folder-new" => {
            let mut name = "New folder".to_string();
            let mut n = 2;
            while order.contains(&name) {
                name = format!("New folder {n}");
                n += 1;
            }
            order.push(name.clone());
            if !value.is_empty() {
                a.settings.menu_folder_of.insert(value.to_string(), name.clone());
            }
            // straight into naming it, with its (empty or new) list beside the menu
            let b = a.ui.global::<Bridge>();
            b.set_models_folder(name.as_str().into());
            b.set_renaming(format!("folder:{name}").into());
        }
        "folder-rename" => {
            let (old, new) = value.split_once('\n').unwrap_or((value, ""));
            let new: String = new.trim().chars().take(40).collect();
            if new.is_empty() || new == old {
                return;
            }
            let moved: Vec<String> = model_rows(a).iter().filter(|m| m.group.as_str() == old).map(|m| m.name.to_string()).collect();
            for id in moved {
                if menu_home(a, &id) == new {
                    a.settings.menu_folder_of.remove(&id);
                } else {
                    a.settings.menu_folder_of.insert(id, new.clone());
                }
            }
            if order.contains(&new) {
                order.retain(|f| f != old);
            } else if let Some(f) = order.iter_mut().find(|f| f.as_str() == old) {
                *f = new.clone();
            }
            let b = a.ui.global::<Bridge>();
            if b.get_models_folder().as_str() == old {
                b.set_models_folder(new.as_str().into());
            }
            log(&format!("model menu: folder {old} -> {new}"));
        }
        "folder-delete" => {
            if menu_homes(a).iter().any(|h| h == value) {
                return; // Strata, llama.cpp, Basalt and model folders stay
            }
            a.settings.menu_folder_of.retain(|_, f| f != value);
            order.retain(|f| f != value);
            let b = a.ui.global::<Bridge>();
            if b.get_models_folder().as_str() == value {
                b.set_models_folder(b.get_current_group());
            }
        }
        "folder-up" | "folder-down" => {
            if let Some(i) = order.iter().position(|f| f == value) {
                let j = if kind == "folder-up" { i.checked_sub(1) } else { (i + 1 < order.len()).then_some(i + 1) };
                if let Some(j) = j {
                    order.swap(i, j);
                }
            }
        }
        _ => {}
    }
    a.settings.menu_folders = order;
}

/// The model menu's folders: the user's order first (their empty folders too), then any others in the order their
/// first model appears; each with "N models" (and the model in use, if it's there) and whether it's the user's own.
/// Also the folder of the model in use.
fn model_groups(rows: &[ModelInfo], current: &str, order: &[String], homes: &[String]) -> (Vec<FolderInfo>, String) {
    let mut names: Vec<String> = vec![];
    for n in order.iter().chain(rows.iter().map(|m| &m.group).map(|g| g.as_str()).map(String::from).collect::<Vec<_>>().iter()) {
        if !n.is_empty() && !names.contains(n) {
            names.push(n.clone());
        }
    }
    let mut cur = String::new();
    let mut out = vec![];
    for n in names {
        let ms: Vec<&ModelInfo> = rows.iter().filter(|m| m.group.as_str() == n).collect();
        let custom = !homes.contains(&n);
        if ms.is_empty() && !custom {
            continue; // one of the usual folders, emptied: nothing to show
        }
        let using = ms.iter().find(|m| m.name.as_str() == current).map(|m| m.label.to_string());
        if using.is_some() {
            cur = n.clone();
        }
        let many = match ms.len() {
            0 => "empty".to_string(),
            1 => "1 model".to_string(),
            k => format!("{k} models"),
        };
        let label = match &using { Some(l) => format!("{many} · {l} in use"), None => many };
        out.push(FolderInfo { name: n.into(), label: label.into(), current: using.is_some(), custom });
    }
    (out, cur)
}

/// Set the same thing in the panel and, while it's open, the full settings window.
fn each_bridge(a: &App, f: impl Fn(&Bridge)) {
    f(&a.ui.global::<Bridge>());
    if let Some(w) = &a.full {
        f(&w.global::<Bridge>());
    }
}

/// Read the extensions folder again (after a pack was added, changed, switched or removed).
fn reload_packs(a: &mut App) {
    files::forget();
    a.settings.services = packs::load(&a.settings.packs_dir).into_iter().filter_map(|p| p.service).collect();
    a.packs_key.clear();
    push_gateway(a);
    refresh(a);
}

fn start_gateway(settings: Settings, logs: PathBuf) {
    gateway::start(settings, logs, |cmd| later(move |a| text_cmd(a, cmd)));
}

/// Have the add-ons run that are on (each only as it was approved).
fn sync_addons(a: &mut App) {
    let on = |x: &addons::Addon| a.settings.addons.get(&x.id).filter(|g| g.on && x.error.is_none()).map(|g| g.hash.clone());
    let list = a.addons.iter().filter_map(|x| Some((x.clone(), on(x)?))).collect();
    addons::want(&a.paths.settings, list);
}

/// Settings › Extensions › Add-ons: each one, and its own switches under it.
fn addon_rows(a: &App) -> Vec<AddonRow> {
    let mut out = vec![];
    for x in &a.addons {
        let on = a.settings.addons.get(&x.id).is_some_and(|g| g.on);
        let (says, rows) = if on { addons::look(&x.id) } else { Default::default() };
        let asks = a.addon_ask.as_deref() == Some(&x.id);
        let body = match &x.error {
            Some(e) => e.clone(),
            None if asks => format!("Turn it on? It runs {} as you, from {}: like any program you start, it can read your files and use the network. Only turn on add-ons you trust.", x.run_line(), x.dir.display()),
            None => [x.description.as_str(), says.as_str()].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n"),
        };
        out.push(AddonRow { addon: x.id.as_str().into(), key: "".into(), title: x.title().into(), body: body.into(), on: on || asks, asks, broken: x.error.is_some(), link: "".into() });
        for r in rows {
            out.push(AddonRow { addon: x.id.as_str().into(), key: r.key.into(), title: r.title.into(), body: r.text.into(), on: r.on, asks: false, broken: false, link: r.link.into() });
        }
    }
    out
}

/// Settings › Extensions › CPU temperature: Get, its answer (yes / no), and Remove.
fn cpu_temperature(a: &mut App, what: &str) {
    let get = match what {
        "yes" => true,
        "remove" => false,
        _ => {
            tempget::ask(what == "ask");
            return refresh(a);
        }
    };
    let window = a.full.as_ref().map(|w| hwnd_of(w)).unwrap_or_else(|| hwnd_of(&a.ui));
    tempget::go(get, window, || later(refresh), move |ok| later(move |a| {
        if ok {
            a.settings.set_ext("cputemp", get);
            a.settings.save(&a.paths.settings);
            tempget::ON.store(get, Ordering::Relaxed);
            kick(a);
        }
        refresh(a);
    }));
    refresh(a);
}

/// The user said yes: remember what its files are now, and start it.
fn addon_on(a: &mut App, id: &str) {
    a.addon_ask = None;
    let Some(dir) = a.addons.iter().find(|x| x.id == id && x.error.is_none()).map(|x| x.dir.clone()) else { return };
    let id = id.to_string();
    std::thread::spawn(move || {
        let r = addons::fingerprint(&dir);
        later(move |a| {
            match r {
                Ok(hash) => {
                    log(&format!("add-on {id}: on"));
                    a.settings.addons.insert(id, addons::Grant { on: true, hash });
                    a.settings.save(&a.paths.settings);
                    sync_addons(a);
                }
                Err(e) => toast(a, &format!("That add-on couldn't be turned on: {e}")),
            }
            refresh(a);
        });
    });
}

/// Start or stop what the modules need: the gateway (and the servers it runs), sharing,
/// and the poller's NVIDIA hotspot reader.
fn apply_extensions(a: &mut App) {
    a.hotspot_on.store(a.settings.ext("hotspot"), Ordering::Relaxed);
    tempget::ON.store(a.settings.ext("cputemp"), Ordering::Relaxed);
    if a.settings.ext("gateway") && !a.halted {
        let logs = a.paths.log_dir.clone();
        start_gateway(a.settings.clone(), logs);
    } else if let Some(h) = gateway::hub() {
        h.stop_all();
    }
    push_gateway(a);
    sync_sharing(a);
}

/// End "Keep offline": open the gateway again (models still load only when asked for).
fn resume(a: &mut App) {
    a.halted = false;
    log("keep offline: off");
    apply_extensions(a);
    refresh(a);
}

/// Open (or bring forward) the full settings window, on page `tab` when given.
fn open_full(a: &mut App, tab: Option<&str>) {
    if let Some(w) = &a.full {
        if let Some(t) = tab {
            let b = w.global::<Bridge>();
            b.set_tab(t.into());
            b.set_model_sel("".into());
        }
        let _ = w.show();
        w.window().with_winit_window(|ww| {
            // show() leaves a minimized window minimized, and focusing one does nothing: the button seemed dead
            if ww.is_minimized() == Some(true) {
                ww.set_minimized(false);
            }
            // left on a screen that's gone: bring it back onto one
            if let (Ok(p), size) = (ww.outer_position(), ww.outer_size()) {
                let wa = win::work_area_at(p.x + size.width as i32 / 2, p.y + 20);
                let (x, y) = (p.x.clamp(wa.left, (wa.right - size.width as i32).max(wa.left)), p.y.clamp(wa.top, (wa.bottom - 60).max(wa.top)));
                if (x - p.x).abs() > size.width as i32 / 2 || y != p.y {
                    ww.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
                }
            }
            ww.focus_window();
        });
        log("full settings brought back");
        return;
    }
    ON_TASKBAR.set(true);
    let made = PanelWindow::new();
    ON_TASKBAR.set(false);
    let Ok(w) = made else {
        log("full settings: the window couldn't be made");
        return;
    };
    w.set_full(true);
    w.global::<Theme>().set_dark(win::system_dark());
    let b = w.global::<Bridge>();
    wire_bridge(&b, true);
    b.set_view("settings".into());
    b.set_tab(tab.unwrap_or("general").into());
    b.set_appear(true);
    w.window().on_close_requested(|| {
        later(close_full);
        slint::CloseRequestResponse::KeepWindowShown
    });
    w.window().on_winit_window_event(|_, ev| {
        if let winit::event::WindowEvent::Focused(_) = ev {
            later(stack_panel);
        }
        EventResult::Propagate
    });
    a.full = Some(w);
    refresh(a);
    if let Some(w) = &a.full {
        ON_TASKBAR.set(true);
        let _ = w.show();
        ON_TASKBAR.set(false);
        // the real window is only made after this returns: until then there's nothing to set these on
        let weak = w.as_weak();
        let _ = slint::spawn_local(async move {
            let Some(w) = weak.upgrade() else { return };
            let Ok(ww) = w.window().winit_window().await else {
                log("full settings: its window didn't come up");
                return;
            };
            tray::set_window_icon(hwnd_of(&w) as _);
            ww.set_min_inner_size(Some(winit::dpi::LogicalSize::new(760.0, 480.0)));
            ww.set_resizable(true);
            ww.focus_window();
        });
    }
    if a.visible && a.settings.close_on_blur {
        hide_panel(a);
    }
    log("full settings opened");
}

fn close_full(a: &mut App) {
    a.drag = None;
    if let Some(w) = a.full.take() {
        let _ = w.hide();
    }
    stack_panel(a);
}

/// The panel is on top of everything, but it mustn't cover the full settings window while that's in use.
fn stack_panel(a: &mut App) {
    let panel = hwnd_of(&a.ui);
    if panel == 0 {
        return;
    }
    let full = a.full.as_ref().map(|w| hwnd_of(w)).filter(|h| *h != 0 && win::ours_in_front(panel as _));
    win::stack_panel(panel as _, full.map(|h| h as _));
}

/// The panel makes way for the full settings window only while that's in use. A file dialog of it can be left for another
/// app without either window hearing of it, so this looks now and then.
fn keep_on_top(a: &mut App) {
    let panel = hwnd_of(&a.ui);
    if a.visible && panel != 0 && !win::on_top(panel as _) && !win::ours_in_front(panel as _) {
        stack_panel(a);
    }
}

/// The context the text model runs with, or is being started with (0: it's off, or it can't be told).
fn running_ctx(a: &App) -> u32 {
    if a.op.is_some() {
        return a.run_ctx;
    }
    if a.server == Server::Down {
        return 0;
    }
    a.sample.metrics.as_ref().filter(|_| a.server == Server::Ready).and_then(|m| m.max_context).map(|c| c as u32).filter(|c| *c > 0).unwrap_or(a.run_ctx)
}

/// The context the user has a text model at (0: Strata's own).
fn set_ctx(a: &App, id: &str) -> u32 {
    match Engine::of(id).ends() {
        true => Own::find(id, &a.settings).map_or(0, |m| m.ctx()),
        false => a.settings.model_ctx.get(id).copied().or_else(|| a.presets.iter().find(|p| p.name == id).and_then(|p| p.ctx)).unwrap_or(0),
    }
}

/// An app wants a text model with this context: start it so. The user's setting stays as it is, and is used again once
/// the model was unloaded.
fn context_for(a: &mut App, id: &str, ctx: u32, app: &str) {
    if a.op.is_some() {
        return;
    }
    let set = set_ctx(a, id);
    log(&format!("{id} runs with a context of {ctx} for {app} (set to {set})"));
    if Engine::of(id) == Engine::Strata {
        // Strata keeps the last context with the preset: the user's has to be passed at the next start
        a.ctx_touched.insert(id.to_string());
        a.settings.model_ctx.entry(id.to_string()).or_insert(if set > 0 { set } else { STRATA_DEFAULT_CTX as u32 });
        a.settings.save(&a.paths.settings);
    }
    a.quiet = true;
    let want = (ctx != set).then(|| (id.to_string(), ctx, app.to_string()));
    if a.paths.preset != id {
        switch_model(a, id, want);
        if a.op.is_none() {
            begin(a, Op::Start);
        }
    } else {
        a.app_ctx = want;
        begin(a, if a.server == Server::Down { Op::Start } else { Op::Restart });
    }
}

/// The model an app had running with its own context was unloaded: the next start has the user's again. Strata's server
/// is still up with the app's, so it starts again now, unloaded.
fn app_ctx_over(a: &mut App) {
    if a.app_ctx.take().is_some() && a.paths.own.is_none() && a.server != Server::Down && a.op.is_none() {
        a.quiet = true;
        begin(a, if a.settings.load_on_start { Op::Stop } else { Op::Restart });
    }
}

/// Tell the gateway which text model is current, how it's doing, and every text model with its estimate.
fn push_gateway(a: &App) {
    let Some(h) = gateway::hub() else { return };
    h.set_settings(&a.settings);
    h.set_gpu(a.sample.gpu.filter(|g| g.total > 0.0).map(|g| (g.used, g.total, a.sample.mem.as_ref().map(|m| m.shared).unwrap_or(0.0))));
    h.set_text(gateway::TextState {
        current: a.paths.preset.clone(),
        port: a.paths.port,
        engine: a.paths.engine(),
        health: a.polled.then_some(a.server),
        busy: a.op.is_some(),
        failed: a.error.as_ref().map(|(_, text)| gateway::without_folders(text)).unwrap_or_default(),
        used: a.text_used,
        ctx: running_ctx(a),
        naps: a.settings.stays(&a.paths.preset) && a.paths.own.is_none() && strata::idle_unload_min(&a.paths.launch_cfg) > 0,
        models: text_models(a),
    });
    h.set_ollama(a.settings.as_ollama());
}

/// A text model's memory once loaded (GB): Strata fills the card by design (its expert cache takes what's free);
/// a llama.cpp model is its file size on the GPU, or mostly in RAM with --cpu-moe.
/// Strata's own name for a preset's model (what `strata connect` writes into apps' configs), from its launch config.
fn strata_model_name(preset: &str) -> Option<String> {
    let v = files::json(&win::strata_data()?.join("launch").join(format!("{preset}.json")))?;
    v["model_name"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// The file a llama.cpp model reads pictures and sound with (--mmproj), in bytes: what it takes on the GPU, and in RAM.
fn mmproj_bytes(m: &config::LlamaModel) -> (u64, u64) {
    let n = m.senses().filter(|(_, on)| *on).and_then(|(file, _)| files::len(&file)).unwrap_or(0);
    if m.senses_in_ram() { (0, n) } else { (n, 0) }
}

fn gib(b: u64) -> f64 {
    b as f64 / (1u64 << 30) as f64
}

/// llama.cpp's own GPU memory beyond the weights and the context cache (work buffers, CUDA): measured 1.9 GB for
/// Gemma 4 26B-A4B with its vision file at 16K (2026-12-20).
const LLAMA_OVERHEAD_GB: f64 = 1.8;
/// llama.cpp's buffers beyond weights and context cache, fitted to what llama-server really used with three models
/// (dense and MoE, 14-23 GB files; within about half a GB): with the whole model on the GPU, with only some
/// layers there (the output layer stays in RAM), extra for a vision file's encoder, and for a draft model
const LLAMA_BUFFERS_GB: f64 = 0.7;
const LLAMA_BUFFERS_PARTIAL_GB: f64 = 0.55;
const LLAMA_VISION_BUFFERS_GB: f64 = 1.2;
const LLAMA_DRAFT_BUFFERS_GB: f64 = 0.3;
/// Left free on the card beside a suggested setting, so other apps' use doesn't spill the model into shared memory.
const LLAMA_HEADROOM_GB: f64 = 0.4;

/// A llama.cpp MoE model's (layers, suggested layers' experts in RAM): the last layers' experts go on the GPU while
/// they fit in what's free there now (beside other apps), after the rest of the model, the vision file, the context
/// cache, llama.cpp's own buffers and some headroom. None for a dense model or one whose file can't be read.
fn moe_suggest(a: &App, m: &config::LlamaModel) -> Option<(u32, u32)> {
    let l = gguf::layout_cached(&m.gguf)?;
    if l.expert_bytes.iter().all(|b| *b == 0) {
        return None;
    }
    let (others, total) = a.sample.others_vram().unwrap_or((1.0, 12.0));
    let budget = total - others.max(0.8) - LLAMA_OVERHEAD_GB - LLAMA_HEADROOM_GB - gib(l.other_bytes) - gib(mmproj_bytes(m).0) - gib(l.kv_bytes(m.ctx));
    let mut used = 0.0;
    let mut in_ram = l.layers;
    for i in (0..l.layers as usize).rev() {
        let e = gib(l.expert_bytes[i]);
        if used + e > budget {
            break;
        }
        used += e;
        in_ram -= 1;
    }
    Some((l.layers, in_ram.max(1)))
}

/// The value after one of `flags` in a llama.cpp model's extra arguments.
fn llama_arg<'a>(m: &'a config::LlamaModel, flags: &[&str]) -> Option<&'a str> {
    m.args.iter().position(|x| flags.contains(&x.as_str())).and_then(|i| m.args.get(i + 1)).map(String::as_str)
}

/// Bytes per value of a context-cache type, against f16.
fn kv_type_factor(t: Option<&str>) -> f64 {
    match t.unwrap_or("f16") {
        "f32" => 2.0,
        "q8_0" => 34.0 / 64.0,
        "q5_1" => 24.0 / 64.0,
        "q5_0" => 22.0 / 64.0,
        "q4_1" => 20.0 / 64.0,
        "q4_0" | "iq4_nl" => 18.0 / 64.0,
        _ => 1.0, // f16, bf16
    }
}

/// The parts of a llama.cpp model's VRAM at `ctx` tokens (GiB): weights on the GPU (the layers set to go there,
/// minus experts kept in RAM), the vision file, the context cache (its type from -ctk / -ctv, only for the layers on
/// the GPU) and a draft model. llama.cpp's own buffers come on top.
fn llama_vram_parts(m: &config::LlamaModel, ctx: u32) -> Option<(f64, f64, f64, f64)> {
    let l = gguf::layout_cached(&m.gguf)?;
    let n = if !m.cpu_moe { 0 } else if m.cpu_moe_layers == 0 { l.layers as usize } else { (m.cpu_moe_layers as usize).min(l.layers as usize) };
    let gpu_exp: u64 = l.expert_bytes[n..].iter().sum();
    // -ngl below the layer count: that share of the layers (and their cache) is on the GPU, the output layer isn't
    let frac = if m.gpu_layers < 0 || m.gpu_layers as u32 >= l.layers { 1.0 } else { m.gpu_layers as f64 / l.layers as f64 };
    let weights = gib(l.other_bytes + gpu_exp) * frac + gib(mmproj_bytes(m).0);
    let kv_f = (kv_type_factor(llama_arg(m, &["-ctk", "--cache-type-k"])) + kv_type_factor(llama_arg(m, &["-ctv", "--cache-type-v"]))) / 2.0;
    let kv = gib(l.kv_bytes(ctx)) * kv_f * frac;
    let draft = llama_arg(m, &["--model-draft", "-md", "--spec-draft-model"]).and_then(|p| files::len(p.as_ref())).map(gib).unwrap_or(0.0);
    Some((weights, kv, draft, frac))
}

/// A llama.cpp model's estimated VRAM at `ctx` tokens (GiB): `llama_vram_parts` plus llama.cpp's buffers (more when
/// the whole model, output layer included, is on the GPU). None when the GGUF header can't be read.
fn llama_vram_at(m: &config::LlamaModel, ctx: u32) -> Option<f64> {
    let (weights, kv, draft, frac) = llama_vram_parts(m, ctx)?;
    let buffers = if frac >= 1.0 { LLAMA_BUFFERS_GB } else { LLAMA_BUFFERS_PARTIAL_GB }
        + if mmproj_bytes(m).0 > 0 { LLAMA_VISION_BUFFERS_GB } else { 0.0 }
        + if draft > 0.0 { LLAMA_DRAFT_BUFFERS_GB } else { 0.0 };
    Some(weights + kv + draft + buffers)
}

/// A Strata preset's model file (the GGUF its launch file passes as --native) and its context cache's size against
/// f16 (--kv int8 / int4), from Strata's launch file.
fn strata_model(preset: &str) -> Option<(PathBuf, f64)> {
    let kv = match strata_arg(preset, "--kv").as_deref() {
        Some("int8") => 34.0 / 64.0,
        Some("int4") => 18.0 / 64.0,
        _ => 1.0,
    };
    Some((PathBuf::from(strata_arg(preset, "--native")?), kv))
}

/// The launch file Strata keeps for a preset.
fn strata_launch(preset: &str) -> Option<Arc<serde_json::Value>> {
    let file = win::strata_data()?.join("launch").join(format!("{preset}.json"));
    files::json(&file)
}

/// An argument in it.
fn strata_arg(preset: &str, flag: &str) -> Option<String> {
    let v = strata_launch(preset)?;
    let args: Vec<&str> = v["args"].as_array()?.iter().filter_map(|x| x.as_str()).collect();
    args.iter().position(|a| *a == flag).and_then(|i| args.get(i + 1)).map(|s| s.to_string())
}

/// A Strata preset's context cache at `ctx` tokens (GiB), from its model's layout.
fn strata_cache_gb(preset: &str, ctx: u32) -> Option<f64> {
    let (file, kv) = strata_model(preset)?;
    let l = gguf::layout_cached(&file)?;
    (ctx > 0).then(|| gib(l.kv_bytes(ctx)) * kv)
}

/// Strata's context when a launch names none (its strata_control/default_context.py).
const STRATA_DEFAULT_CTX: u64 = 131072;

fn ctx_label_or(c: u32) -> String {
    if c > 0 { ctx_label(c) } else { String::new() }
}

/// What of a llama.cpp model isn't on the GPU: experts and layers kept in RAM, and the word tables (GiB).
fn llama_ram(m: &config::LlamaModel) -> Option<f64> {
    let (model, ..) = llama_vram_parts(m, m.ctx)?;
    let l = gguf::layout_cached(&m.gguf)?;
    let file = gib(l.expert_bytes.iter().sum::<u64>() + l.other_bytes + l.embd_bytes);
    let (gpu, ram) = mmproj_bytes(m);
    Some((file - (model - gib(gpu))).max(0.0) + gib(ram))
}

/// (VRAM, RAM) it takes in all, as set up now.
fn llama_need(m: &config::LlamaModel) -> Option<(f64, f64)> {
    Some((llama_vram_at(m, m.ctx)?, llama_ram(m)?))
}

/// What a llama.cpp model takes at `ctx`, the model itself included, in words.
fn llama_cost(m: &config::LlamaModel, ctx: u32) -> Option<String> {
    let (model, kv, draft, _) = llama_vram_parts(m, ctx)?;
    let total = llama_vram_at(m, ctx)?;
    let mut parts = vec![format!("model {model:.1}"), format!("context {kv:.1}")];
    if draft > 0.0 {
        parts.push(format!("draft {draft:.1}"));
    }
    parts.push(format!("working space {:.1}", (total - model - kv - draft).max(0.0)));
    let ram = llama_ram(m)?;
    let ram = if ram >= 0.5 { format!(" In RAM: ~{ram:.1} GB of the model.") } else { String::new() };
    Some(format!("At {}: ~{total:.1} GB of VRAM ({}).{ram}", ctx_label(ctx), parts.join(", ")))
}

/// What a Strata preset takes: its model's files (it fits them into VRAM and RAM itself) and the context cache.
fn strata_cost(preset: &str, ctx: u32) -> Option<String> {
    let (model, table) = strata_sizes(preset)?;
    let table = if table > 0.0 { format!(", plus a {table:.1} GB word table") } else { String::new() };
    let cache = strata_cache_gb(preset, ctx).map(|c| format!(" Context at {}: ~{c:.1} GB.", ctx_label(ctx))).unwrap_or_default();
    Some(format!("Model: ~{model:.1} GB across VRAM and RAM{table}.{cache}"))
}

/// The VRAM Strata fills with a model: it takes what there is, less a reserve.
const STRATA_VRAM: f64 = 11.0;

/// (VRAM, RAM) a preset takes in all: Strata fills the card, the rest is in RAM.
fn strata_need(preset: &str, ctx: u32) -> Option<(f64, f64)> {
    let (model, table) = strata_sizes(preset)?;
    let all = model + table + strata_cache_gb(preset, ctx).unwrap_or(0.0);
    let vram = all.min(STRATA_VRAM);
    Some((vram, all - vram))
}

/// "~11.3 GB VRAM + ~22.7 GB RAM"
fn need_text((vram, ram): (f64, f64)) -> String {
    if ram >= 0.5 { format!("~{vram:.1} GB VRAM + ~{ram:.1} GB RAM") } else { format!("~{vram:.1} GB VRAM") }
}

/// The sizes of a preset's model and of its word table (GiB).
fn strata_sizes(preset: &str) -> Option<(f64, f64)> {
    let (file, _) = strata_model(preset)?;
    // some builds keep the experts in the file they came from: then that one is the model's size
    let size = |p: &std::path::Path| files::len(p).unwrap_or(0);
    let source = strata_launch(preset).and_then(|v| v["custom_source"].as_str().map(PathBuf::from));
    let model = size(&file).max(source.map(|p| size(&p)).unwrap_or(0));
    if model == 0 {
        return None;
    }
    let table = strata_arg(preset, "--ple-gguf").and_then(|p| files::len(p.as_ref())).map(gib).unwrap_or(0.0);
    Some((gib(model), table))
}

/// The context sizes a model's menu offers.
const CTX_STEPS: [u32; 10] = [8192, 16384, 24576, 32768, 49152, 65536, 131072, 262144, 524288, 1048576];

/// "24K", "1M".
fn ctx_label(c: u32) -> String {
    ctxscale::name(c)
}

/// What the context slider asks while it moves.
fn wire_ctx(b: &Bridge) {
    b.on_ctx_stops(|max| ctxscale::stops(max.max(0) as u32).len() as i32);
    b.on_ctx_stop(|i, max| ctxscale::stop(i, max.max(0) as u32).min(i32::MAX as u32) as i32);
    b.on_ctx_place(|ctx, max| ctxscale::place(ctx.max(0) as u32, max.max(0) as u32));
    b.on_ctx_name(|c| ctxscale::name(c.max(0) as u32).into());
    b.on_ctx_exact(|c| ctxscale::exact(c.max(0) as u32).into());
    b.on_gb(|g| format!("{g:.1}").into());
}

/// For the slider: what a model takes without its context (GiB), and what 1K of context adds: of the layers that keep
/// all of it, and of the sliding-window ones, up to their window.
fn ctx_costs(r: &mut ModelInfo, base: f64, l: &gguf::Layout, factor: f64) {
    r.mem_base = base as f32;
    r.kv_full = (gib(l.kv_full_per_token * 1024) * factor) as f32;
    r.kv_swa = (gib(l.kv_swa_per_token * 1024) * factor) as f32;
    r.kv_window = l.swa_window.min(i32::MAX as u32) as i32;
}

/// A model's context choices: the usual sizes up to what it was trained for (`max`; unknown: up to 128K), the one
/// set now if it's another size, each with its estimate, then "Custom…".
fn ctx_choices(max: u64, current: u32, est: impl Fn(u32) -> Option<f64>) -> Vec<Choice> {
    let top = if max > 0 { max } else { 131072 };
    let mut sizes: Vec<u32> = CTX_STEPS.iter().copied().filter(|c| *c as u64 <= top).collect();
    if current > 0 && !sizes.contains(&current) {
        sizes.push(current);
        sizes.sort();
    }
    let mut out: Vec<Choice> = sizes
        .into_iter()
        .map(|c| Choice {
            key: c.to_string().into(),
            label: match est(c) { Some(g) => format!("{} · ~{g:.1} GB", ctx_label(c)), None => ctx_label(c) }.into(),
        })
        .collect();
    out.push(Choice { key: "custom".into(), label: "Custom…".into() });
    out
}

/// A typed context size: "40K", "40k", "1M", "0.5m", "40000", or a bare small number meaning thousands ("40").
fn parse_ctx(text: &str) -> Option<u32> {
    let t = text.trim().to_ascii_lowercase().replace([' ', ','], "");
    let (num, mul) = if let Some(n) = t.strip_suffix('m') {
        (n, 1048576.0)
    } else if let Some(n) = t.strip_suffix('k') {
        (n, 1024.0)
    } else {
        (t.as_str(), 1.0)
    };
    let v: f64 = num.parse().ok().filter(|v: &f64| v.is_finite() && *v > 0.0)?;
    let v = if mul == 1.0 && v <= 1024.0 { v * 1024.0 } else { v * mul };
    (v >= 1024.0 && v <= (1u64 << 31) as f64).then(|| v.round() as u32)
}

/// `llama_vram_at`, or a rough guess from the file's size when its layout can't be read.
fn llama_vram_est(m: &config::LlamaModel, ctx: u32) -> f64 {
    llama_vram_at(m, ctx).unwrap_or_else(|| {
        let size = files::len(&m.gguf).map(gib).unwrap_or(4.0);
        let kv = ctx as f64 / 65536.0; // roughly half a GB of cache per 32K tokens for small models
        if m.cpu_moe { (size * 0.12 + 1.5 + kv).min(11.0) } else { size + 0.3 + kv }
    })
}

/// A llama.cpp model's (VRAM, RAM) in GiB from its file's layout, with its experts split as set.
fn llama_estimate(m: &config::LlamaModel) -> Option<(f64, f64)> {
    let vram = llama_vram_at(m, m.ctx)?;
    let l = gguf::layout_cached(&m.gguf)?;
    let n = if !m.cpu_moe { 0 } else if m.cpu_moe_layers == 0 { l.layers as usize } else { (m.cpu_moe_layers as usize).min(l.layers as usize) };
    let ram_exp: u64 = l.expert_bytes[..n].iter().sum();
    Some((vram, gib(l.embd_bytes + ram_exp + mmproj_bytes(m).1) + 0.5))
}

/// What a llama.cpp model takes on the card at any context, as it's set up now.
fn llama_ctx_cost(m: &config::LlamaModel) -> Option<gateway::CtxCost> {
    let l = gguf::layout_cached(&m.gguf)?;
    let (_, kv, _, _) = llama_vram_parts(m, m.ctx)?;
    let plain = gib(l.kv_bytes(m.ctx));
    let f = if plain > 0.0 { kv / plain } else { 1.0 };
    Some(gateway::CtxCost {
        base: llama_vram_at(m, m.ctx)? - kv,
        full: gib(l.kv_full_per_token * 1024) * f,
        swa: gib(l.kv_swa_per_token * 1024) * f,
        window: l.swa_window,
        max: l.max_ctx.min(u32::MAX as u64) as u32,
    })
}

fn text_models(a: &App) -> Vec<gateway::TextModel> {
    let s = &a.settings;
    let mut out: Vec<gateway::TextModel> = vec![];
    let mut strata = |id: &str| {
        if out.iter().any(|m| m.id == id) {
            return;
        }
        let ctx = s.model_ctx.get(id).copied().or_else(|| a.presets.iter().find(|p| p.name == id).and_then(|p| p.ctx)).unwrap_or(0);
        out.push(gateway::TextModel {
            id: id.to_string(),
            label: s.model_label(id),
            vram: STRATA_VRAM,
            ram: 16.0,
            ram_all: strata_need(id, ctx).map(|n| n.1).unwrap_or(16.0),
            large: s.large.get(id).copied().unwrap_or(true),
            backend: "strata".into(),
            ctx,
            aliases: strata_model_name(id).into_iter().collect(),
            // (it fits itself into VRAM and RAM: only the most it was made for counts)
            cost: gateway::CtxCost { max: strata_model(id).and_then(|(f, _)| gguf::layout_cached(&f)).map_or(0, |l| l.max_ctx.min(u32::MAX as u64) as u32), ..Default::default() },
        });
    };
    for p in &a.presets {
        strata(&p.name);
    }
    if Engine::of(&a.paths.preset) == Engine::Strata {
        strata(&a.paths.preset.clone());
    }
    for m in s.llama_shown() {
        let id = format!("{LLAMA_PREFIX}{}", m.name);
        let size = files::len(&m.gguf).map(gib).unwrap_or(4.0);
        let kv = m.ctx as f64 / 65536.0; // roughly half a GB of cache per 32K tokens for small models
        let (mut vram, ram) = llama_estimate(m).unwrap_or(if m.cpu_moe { ((size * 0.12 + 1.5 + kv).min(11.0), size) } else { (size + 0.3 + kv, 1.0) });
        // running now: what it really takes
        if id == a.paths.preset && a.server == Server::Ready {
            if let Some(v) = a.sample.mem.and_then(|m| m.qwen_dedicated).filter(|v| *v > 0.3) {
                vram = v + 0.2;
            }
        }
        out.push(gateway::TextModel {
            label: s.model_label(&id),
            large: s.large.get(&id).copied().unwrap_or(vram > 8.0 || ram > 10.0),
            id,
            vram,
            ram,
            ram_all: llama_ram(m).unwrap_or(ram),
            backend: "llama".into(),
            ctx: m.ctx,
            // llama-server answers to its file name too
            aliases: [m.gguf.file_name(), m.gguf.file_stem()].into_iter().flatten().map(|n| n.to_string_lossy().into_owned()).collect(),
            cost: llama_ctx_cost(m).unwrap_or_default(),
        });
    }
    for m in s.basalt_shown() {
        let id = format!("{BASALT_PREFIX}{}", m.name);
        let f = basalt::facts(&m.file);
        // like Strata it fills the card, and keeps in RAM what fits there
        let (vram, ram) = f.as_ref().and_then(|f| basalt_need(m, f)).unwrap_or((STRATA_VRAM, 16.0));
        out.push(gateway::TextModel {
            label: s.model_label(&id),
            large: s.large.get(&id).copied().unwrap_or(vram > 8.0 || ram > 10.0),
            id,
            vram,
            ram: ram.min(16.0),
            ram_all: ram,
            backend: Engine::Basalt.key().into(),
            ctx: m.ctx,
            // its file's name, as with llama.cpp
            aliases: [m.file.file_name(), m.file.file_stem()].into_iter().flatten().map(|n| n.to_string_lossy().into_owned()).collect(),
            cost: gateway::CtxCost { max: f.map_or(0, |f| f.layout.max_ctx.min(u32::MAX as u64) as u32), ..Default::default() },
        });
    }
    out
}

/// (VRAM, RAM) a Basalt model takes in all: it fills the card, the rest is in RAM (or read from the drive as it goes,
/// when there's too little). None when its file doesn't say.
fn basalt_need(m: &config::BasaltModel, f: &basalt::Facts) -> Option<(f64, f64)> {
    let all = gib(f.model + if m.vision { f.vision } else { 0 } + f.layout.kv_bytes(m.ctx.min(16384)));
    let vram = all.min(STRATA_VRAM);
    // only experts can be elsewhere
    (f.model > 0).then(|| (vram, (all - vram).min(gib(f.experts))))
}

/// The gateway's requests for the text model: start it, switch to another, unload it.
fn text_cmd(a: &mut App, cmd: gateway::TextCmd) {
    match cmd {
        gateway::TextCmd::Start => {
            if a.op.is_none() && a.server == Server::Down {
                begin(a, Op::Start);
            }
        }
        gateway::TextCmd::Switch(id) => switch_model(a, &id, None),
        gateway::TextCmd::Context(id, ctx, app) => context_for(a, &id, ctx, &app),
        gateway::TextCmd::Rest(id) => rest_text(a, &id),
        gateway::TextCmd::Unload => {
            if a.op.is_none() && a.server != Server::Down {
                begin(a, Op::Unload);
            }
        }
    }
    push_gateway(a);
}

/// One step towards how the default model waits while no other is used; the gateway's regular check asks for the next.
fn rest_text(a: &mut App, id: &str) {
    if a.op.is_some() || !a.settings.is_default(id) {
        return;
    }
    let rest = a.settings.rest(id);
    a.quiet = true;
    if rest == Rest::Offline && a.server != Server::Down {
        begin(a, Op::Stop);
    } else if a.paths.preset != id {
        switch_model(a, id, None);
    } else if rest == Rest::Ready && a.server == Server::Unloaded {
        begin(a, Op::Restart);
    } else {
        a.quiet = false;
        if rest == Rest::Standby && a.server == Server::Down {
            stand_by(a, id);
        }
    }
}

/// The default model's server, started in the background: that can take minutes (Strata checks its files, or updates
/// itself), and no other model should have to wait for it.
fn stand_by(a: &mut App, id: &str) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::Relaxed) {
        return;
    }
    a.run_ctx = a.settings.model_ctx.get(id).copied().unwrap_or_else(|| preset_ctx(a, id));
    let mut more = strata_idle(a, id);
    more.extend(["--port".to_string(), a.settings.strata_port.to_string()]);
    if let Some(c) = a.settings.model_ctx.get(id) {
        more.extend(["--context".to_string(), c.to_string()]);
    }
    let (cmd, cfg, port, logs, id) = (a.paths.strata.clone(), a.paths.launch_cfg.clone(), a.paths.port, a.paths.log_dir.clone(), id.to_string());
    std::thread::spawn(move || {
        log(&format!("{id}: its server starts in the background (standby)"));
        let r = strata_start(&cmd, &cfg, &id, port, &more, &logs, true);
        BUSY.store(false, Ordering::Relaxed);
        if let Err((t, e)) = r {
            log(&format!("{id}: not on standby, until a model is asked for: {t}: {e}"));
            by_hand();
        }
        later(|a| kick(a));
    });
}

/// Settings › Models' voice and image rows.
/// A voice or image model's numbers for its tab, all without asking the model: which process holds its port,
/// that process's memory and uptime from Windows, its use from the gateway's own count.
fn model_use(a: &App, id: &str) -> Option<monitor::ModelUse> {
    let s = a.settings.services.iter().find(|s| s.id == id)?;
    let pid = sys::port_owner(s.port);
    let info = pid.and_then(sys::proc_info);
    let u = gateway::hub().map(|h| h.usage(id)).unwrap_or_default();
    Some(monitor::ModelUse {
        vram: pid.and_then(sys::vram_of),
        ram: info.map(|i| i.0),
        uptime_s: info.map(|i| i.1),
        requests: u.requests,
        inflight: u.inflight,
        last_ago_s: u.last_used.map(|t| t.elapsed().as_secs_f64()),
        last_ms: u.last_ms,
        busy: u.busy,
        port: s.port,
    })
}

fn service_rows(a: &App) -> Vec<ModelInfo> {
    let s = &a.settings;
    let loaded = gateway::hub().map(|h| h.loaded_services()).unwrap_or_default();
    s.services
        .iter()
        .map(|v| {
            let installed = v.available();
            let is_loaded = loaded.iter().any(|(id, l)| id == &v.id && *l);
            let what = match v.backend.as_str() {
                "breeze" => "Voice · fast · Breeze-TTS-2",
                "audiocpp" if v.kind == "hearing" => "Speech to text · audio.cpp",
                "audiocpp" => "Voice · high quality · audio.cpp",
                k => match k {
                    image_apps::SWARM => "Images · SwarmUI",
                    image_apps::OPENAI => "Images · OpenAI-compatible",
                    _ => "Images · ComfyUI",
                },
            };
            let is_loading = gateway::hub().is_some_and(|h| h.loading(&v.id));
            let detail = if !installed {
                format!("{what} · not installed")
            } else if is_loading {
                format!("{what} · loading…")
            } else {
                let takes = if v.on_cpu() { "on the CPU".to_string() } else { format!("~{:.0} GB VRAM", v.vram_gb) };
                format!("{what} · {takes}{}", if is_loaded { " · loaded" } else { "" })
            };
            ModelInfo {
                name: v.id.clone().into(),
                label: s.model_label(&v.id).into(),
                custom: s.model_names.get(&v.id).is_some_and(|n| !n.trim().is_empty()),
                detail: detail.into(),
                hidden: false,
                llama: false,
                basalt: Default::default(),
                ctx: 0,
                moe: false,
                path: if v.external { format!("http://127.0.0.1:{}", v.port) } else if installed { v.model.display().to_string() } else { format!("{} · {}", v.exe.display(), v.model.display()) }.into(),
                restart: false,
                external: v.external,
                start_file: if v.external { v.start_file.display().to_string().into() } else { "".into() },
                kind: v.kind.clone().into(),
                policy: s.policy.get(&v.id).cloned().unwrap_or_else(|| "auto".into()).into(),
                large: v.large,
                idle: s.idle_min.get(&v.id).copied().unwrap_or(10) as i32,
                loaded: is_loaded,
                installed,
                experts: if v.backend == "audiocpp" && v.kind == "voice" { v.cpu_expert_layers as i32 } else { -1 },
                vram: if v.on_cpu() { format!("~{:.1} GB RAM", v.ram_gb) } else { format!("~{:.0} GB VRAM, ~{:.0} GB RAM", v.vram_gb, v.ram_gb) }.into(),
                senses: 0, senses_ram: false, senses_title: "".into(), senses_note: "".into(), tested: "".into(), tested_note: "".into(), tested_now: "".into(), testing: false, picked: false, queued: false, failed: "".into(), of_best: 0.0, sees: false, hears: false, tools: false, thinks: false, loading: is_loading, slowed: false, cpu: v.on_cpu(),
                vram_est: "".into(),
                short: "".into(),
                mem_tip: "".into(),
                need: "".into(),
                ctx_choices: ModelRc::default(),
        setups: ModelRc::default(),
                max_ctx: 0,
                mem_base: 0.0, kv_full: 0.0, kv_swa: 0.0, kv_window: 0, layer_gb: 0.0, app_ctx: "".into(),
                default_ctx: 0,
                layers: 0,
                moe_layers: 0,
                moe_suggest: -1,
                group: "".into(),
                pinned: false,
            }
        })
        .collect()
}

/// The port other devices reach when sharing is on: the gateway (every model), else the text model's own.
fn share_port(a: &App) -> u16 {
    gateway::hub().map(|h| h.port()).filter(|p| *p != 0).unwrap_or(a.paths.port)
}

fn gateway_url() -> String {
    gateway::hub().map(|h| h.port()).filter(|p| *p != 0).map(|p| format!("http://127.0.0.1:{p}/v1")).unwrap_or_default()
}

/// Claude Desktop's config, and whether it already lists this tray as an MCP server.
fn claude_config() -> PathBuf {
    #[cfg(unix)]
    return linux::dirs::config_home().join("Claude").join("claude_desktop_config.json");
    #[cfg(windows)]
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join(r"Claude\claude_desktop_config.json")
}

fn claude_has_mcp() -> bool {
    files::json(&claude_config())
        .map(|v| v["mcpServers"]["local-models"].is_object())
        .unwrap_or(false)
}

/// Add (or update) the "local-models" MCP server in Claude Desktop's config, keeping a backup and every other entry.
fn claude_add_mcp(exe: &std::path::Path) -> Result<(), String> {
    let path = claude_config();
    let dir = path.parent().ok_or("no APPDATA")?;
    if !dir.is_dir() {
        return Err("Claude Desktop isn't installed for this user".into());
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| "{}".into());
    let mut v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("its config isn't valid JSON ({e}); not touching it"))?;
    if path.is_file() {
        std::fs::copy(&path, path.with_extension("json.bak")).map_err(|e| format!("couldn't back up its config: {e}"))?;
    }
    if !v["mcpServers"].is_object() {
        v["mcpServers"] = serde_json::json!({});
    }
    v["mcpServers"]["local-models"] = serde_json::json!({ "command": exe.display().to_string(), "args": ["--mcp"] });
    let r = std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap_or_default()).map_err(|e| e.to_string());
    files::forget();
    r
}

/// The model menu in the panel: from here to there (its list opens at either edge), and the list's width.
const MENU_X: (f32, f32) = (62.0, 312.0);
const LIST_W: f32 = 290.0;

/// The panel's width, and that of what its Models tab opens beside it.
const PANEL_W: f32 = 340.0;
const SIDE_W: f32 = 320.0;

/// What the Models tab opens is at the right of the panel, or at the left where the screen ends.
fn quick_left(a: &App) -> bool {
    let scale = a.ui.window().scale_factor();
    let Some((x, y)) = a.placed else { return false };
    let wa = win::work_area_at(x + (170.0 * scale) as i32, y + 20);
    x + ((PANEL_W + SIDE_W) * scale) as i32 > wa.right && x - (SIDE_W * scale) as i32 >= wa.left
}

/// Where the window goes, from where the panel itself is to be (`x`), and by how much its left part sticks out.
/// `side`: how wide what's open beside the panel is (0: nothing), and whether that's at its left.
fn with_side(x: i32, panel: i32, side: (i32, bool), screen: (i32, i32)) -> (i32, i32) {
    let shift = if side.1 { side.0 } else { 0 };
    let last = (screen.1 - panel - side.0).max(screen.0);
    ((x - shift).clamp(screen.0, last), shift)
}

/// The list opens to the right of the menu, or to the left where the screen ends.
fn side_left(a: &App) -> bool {
    let scale = a.ui.window().scale_factor();
    let Some((x, y)) = a.placed else { return false };
    let wa = win::work_area_at(x + (170.0 * scale) as i32, y + 20);
    x + ((MENU_X.1 + LIST_W) * scale) as i32 > wa.right && x + ((MENU_X.0 - LIST_W) * scale) as i32 >= wa.left
}

fn notify(a: &App, title: &str, text: &str) {
    if a.settings.notifications {
        a.tray.notify(title, text);
    }
}

fn toast(a: &mut App, text: &str) {
    each_bridge(a, |b| b.set_toast(text.into()));
    let weak = a.ui.as_weak();
    let full = a.full.as_ref().map(|w| w.as_weak());
    a.toast.start(slint::TimerMode::SingleShot, Duration::from_millis(1800), move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<Bridge>().set_toast("".into());
        }
        if let Some(w) = full.as_ref().and_then(|w| w.upgrade()) {
            w.global::<Bridge>().set_toast("".into());
        }
    });
}

// ---- operations -----------------------------------------------------------------------------------

fn begin(a: &mut App, op: Op) {
    if a.op.is_some() {
        return;
    }
    if a.paths.preset.is_empty() && matches!(op, Op::Start | Op::Boot | Op::Load | Op::Restart) {
        if op != Op::Boot {
            toast(a, "No model yet: add one first");
            if a.settings.setup_done { get_ui::open(a) } else { open_full(a, Some("welcome")) }
        }
        return;
    }
    log(&format!("begin {op:?}"));
    if let Some(h) = gateway::hub().filter(|_| !matches!(op, Op::Stop | Op::Unload)) {
        h.park(false);
    }
    a.op = Some(op);
    a.error = None;
    if matches!(op, Op::Start | Op::Boot | Op::Restart | Op::Switch | Op::Stop) {
        a.restart_hint = None;
    }
    refresh(a);
    kick(a);
    let strata_cmd = a.paths.strata.clone();
    let log_dir = a.paths.log_dir.clone();
    let port = a.paths.port;
    let launch_cfg = a.paths.launch_cfg.clone();
    let preset = a.paths.preset.clone();
    // a switch stops the preset that was running (on its own port), then starts the new one
    let (stop_preset, stop_port) = match a.switch_from.take() {
        Some(old) if op == Op::Switch => old,
        _ => (preset.clone(), port),
    };
    let lazy = starts_empty(a);
    let keep_up = op == Op::Switch && a.paths.own.is_some() && a.settings.is_default(&stop_preset) && a.settings.rest(&stop_preset) == Rest::Standby;
    let app_ctx = a.app_ctx.as_ref().filter(|c| c.0 == preset).map(|c| c.1);
    let own = a.paths.own.clone().map(|m| match app_ctx { Some(c) => m.with_ctx(c), None => m });
    let tools = test_tools(&a.paths, &a.settings);
    let mut idle = strata_idle(a, &preset);
    if a.paths.own.is_none() {
        idle.extend(["--port".to_string(), a.settings.strata_port.to_string()]);
    }
    // a context picked in Settings › Models (Strata keeps it with the preset from then on)
    let known = a.presets.iter().find(|p| p.name == preset).and_then(|p| p.ctx);
    let picked = app_ctx.or(a.settings.model_ctx.get(&preset).copied());
    if matches!(op, Op::Start | Op::Boot | Op::Restart | Op::Switch | Op::Load) {
        a.run_ctx = own.as_ref().map(|m| m.ctx()).or(picked).or(known).unwrap_or(0);
    }
    if let Some(c) = picked.filter(|c| Some(*c) != known || a.ctx_touched.contains(&preset)) {
        idle.extend(["--context".to_string(), c.to_string()]); // tokens: a custom size isn't always whole K
    }
    std::thread::spawn(move || {
        let start = || strata_start(&strata_cmd, &launch_cfg, &preset, port, &idle, &log_dir, lazy);
        let stop = || -> Result<(), (String, String)> {
            let engine = Engine::of(&stop_preset);
            if engine.ends() {
                return engine::stop(engine, plain(&stop_preset), stop_port, &log_dir).map_err(|e| (format!("Couldn't stop {}", engine.name()), e));
            }
            // the default model on standby keeps its server while another engine has the card: starting it takes a while
            if keep_up && strata::unload(stop_port).is_ok() {
                return Ok(());
            }
            let (ok, last) = strata::run(&strata_cmd, &["launch", "--stop", "--preset", stop_preset.as_str()], &log_dir, "stop");
            if ok || strata::health(stop_port) == Server::Down { Ok(()) } else { Err(("Couldn't stop the model".into(), last)) }
        };
        if let Some(m) = &own {
            let up = || m.start(&tools).map_err(|e| (format!("{} didn't start", m.name()), e));
            let down = || m.stop(&log_dir).map_err(|e| (format!("Couldn't stop {}", m.engine().name()), e));
            let result = match op {
                // at sign-in with "start unloaded", a model of llama.cpp or Basalt isn't started at all: it has no unloaded state here
                Op::Boot if lazy => Ok(()),
                Op::Start | Op::Boot | Op::Load => if m.health() == Server::Down { up() } else { Ok(()) },
                Op::Stop | Op::Unload => down(),
                Op::Restart => down().and_then(|_| up()),
                Op::Switch => stop().and_then(|_| up()),
                Op::Test => Ok(()), // speed_test does its own
            };
            later(move |a| finish(a, op, result));
            return;
        }
        let result = match op {
            Op::Start | Op::Boot => start(),
            Op::Stop => stop(),
            Op::Restart | Op::Switch => stop().and_then(|_| start()),
            Op::Unload => strata::unload(port).map_err(|e| ("Couldn't unload".into(), e)),
            Op::Load => strata::load(port).map_err(|e| ("Couldn't load the model".into(), e)),
            Op::Test => Ok(()),
        };
        later(move |a| finish(a, op, result));
    });
}

/// What a text model can do, for the icons in the list.
fn abilities(s: &Settings, id: &str) -> gguf::Abilities {
    if let Some(name) = id.strip_prefix(LLAMA_PREFIX) {
        let Some(m) = s.llama_models.iter().find(|m| m.name == name) else { return Default::default() };
        let eyes = m.args.iter().position(|a| a == "--mmproj" || a == "-mm").and_then(|i| m.args.get(i + 1)).map(PathBuf::from);
        return gguf::abilities(&m.gguf, eyes.as_deref()).unwrap_or_default();
    }
    if let Some(Own::Basalt(m)) = Own::find(id, s) {
        return basalt::facts(&m.file).map(|f| gguf::Abilities { sees: m.vision && f.vision > 0, ..f.can() }).unwrap_or_default();
    }
    // Strata's presets take tools and an effort; its launch file says whether pictures are on
    let sees = strata_launch(id).is_some_and(|v| {
        v["vision"].as_object().is_some_and(|o| !o.is_empty()) || v["args"].as_array().is_some_and(|a| a.iter().any(|x| x == "--vision"))
    });
    gguf::Abilities { sees, hears: false, tools: true, thinks: true }
}

/// A text model as the speed test starts it.
fn test_model(a: &App, id: &str) -> Option<speedtest::Model> {
    if Engine::of(id).ends() {
        return Own::find(id, &a.settings).map(speedtest::Model::Own);
    }
    let launch = win::strata_data()?.join("launch").join(format!("{id}.json"));
    Some(speedtest::Model::Strata { name: id.into(), port: a.settings.strata_port, launch })
}

fn test_tools(p: &Paths, s: &Settings) -> engine::Tools {
    let think = basalt::Think { effort: s.thinking.clone(), cap: s.thinking_cap };
    engine::Tools { strata: p.strata.clone(), llama_dir: s.llama_dir.clone(), basalt_dir: s.basalt_dir.clone(), think, log_dir: p.log_dir.clone() }
}

fn test_setup(s: &Settings, id: &str) -> String {
    Own::find(id, s).map(|m| speedtest::setup_of(&m)).unwrap_or_default()
}

/// A model's speed test, and whether its settings are still as they were then.
fn tested<'a>(s: &'a Settings, id: &str) -> Option<(&'a speedtest::Tested, bool)> {
    s.speed_tests.get(id).map(|t| (t, t.setup == test_setup(s, id)))
}

/// Measure one model's speed, or several in a row, with an 8K context: whatever runs is stopped for it and started again
/// after the last one. Apps get their turn between two.
fn speed_test(a: &mut App, ids: Vec<String>) {
    if !a.tests.queue.is_empty() || a.op == Some(Op::Test) {
        toast(a, "A speed test is running already");
        return;
    }
    if a.op.is_some() {
        toast(a, "Something is starting or stopping: try again in a moment");
        return;
    }
    if a.halted {
        toast(a, "Turn off Keep offline first");
        return;
    }
    if ids.is_empty() {
        return;
    }
    for id in &ids {
        a.tests.failed.remove(id);
    }
    (a.tests.total, a.tests.done, a.tests.was_up) = (ids.len(), 0, false);
    a.tests.queue = ids.into();
    next_test(a);
}

fn next_test(a: &mut App) {
    if a.op == Some(Op::Test) {
        return;
    }
    let Some(id) = a.tests.queue.front().cloned() else { return };
    if a.halted {
        a.tests.queue.clear();
        end_tests(a);
        return;
    }
    if a.op.is_some() || (a.server != Server::Down && a.sample.metrics.as_ref().is_some_and(|m| m.running + m.queued > 0)) {
        put_off(a, "The model is answering: try again when it's done");
        return;
    }
    a.tests.queue.pop_front();
    a.tests.waiting.clear();
    let Some(model) = test_model(a, &id) else {
        speed_tested(a, &id, Err("it isn't set up any more".into()));
        return;
    };
    let was_up = a.server != Server::Down;
    let running = was_up.then(|| test_model(a, &a.paths.preset)).flatten();
    let tools = test_tools(&a.paths, &a.settings);
    let ids = vec![id.clone(), a.paths.preset.clone()];
    let hub = gateway::hub().filter(|_| a.settings.ext("gateway"));
    log(&format!("speed test: {id}"));
    a.op = Some(Op::Test);
    a.testing = id.clone();
    refresh(a);
    std::thread::spawn(move || {
        let hold = match hub.map(|h| h.reserve(ids)).transpose() {
            Ok(h) => h,
            Err(e) => {
                later(move |a| {
                    a.op = None;
                    a.testing.clear();
                    a.tests.queue.push_front(id);
                    put_off(a, &e);
                });
                return;
            }
        };
        let r = speedtest::run(&tools, &model, running.as_ref());
        let (told, tell) = mpsc::channel();
        later(move |a| {
            a.server = Server::Down;
            a.tests.was_up |= was_up;
            speed_tested(a, &id, r);
            push_gateway(a);
            let _ = told.send(());
        });
        // apps get in again once the gateway knows that the test's server is gone
        let _ = tell.recv_timeout(Duration::from_secs(10));
        drop(hold);
    });
}

/// It can't be tested now. One model: say so. One of several: try again until it can.
fn put_off(a: &mut App, why: &str) {
    if a.tests.total <= 1 {
        a.tests.queue.clear();
        toast(a, why);
        refresh(a);
        return;
    }
    a.tests.waiting = why.split(':').next().unwrap_or(why).to_string();
    refresh(a);
    slint::Timer::single_shot(Duration::from_secs(5), || app(next_test));
}

fn speed_tested(a: &mut App, id: &str, r: Result<f64, String>) {
    a.op = None;
    a.testing.clear();
    a.speed = Speed::new();
    a.tests.done += 1;
    log(&format!("speed test: {id}: {}", match &r { Ok(t) => format!("{t:.1} tok/s"), Err(e) => e.clone() }));
    match r {
        Ok(tok_s) => {
            let setup = test_setup(&a.settings, id);
            a.settings.speed_tests.insert(id.into(), speedtest::Tested { tok_s, on: win::today(), setup });
            a.settings.save(&a.paths.settings);
            a.tests.picked.remove(id);
        }
        Err(e) => {
            a.tests.failed.insert(id.into(), e);
        }
    }
    if a.tests.queue.is_empty() {
        let name = a.settings.model_label(id);
        let text = match (a.tests.total, a.tests.failed.get(id), a.settings.speed_tests.get(id)) {
            (0 | 1, Some(e), _) => format!("{name} couldn't be tested: {e}"),
            (0 | 1, None, Some(t)) => format!("{name}: {:.0} tok/s with an 8K context", t.tok_s),
            _ => {
                let bad = a.tests.failed.len();
                format!("{} models benchmarked{}", a.tests.done.saturating_sub(bad), if bad > 0 { format!(", {bad} failed") } else { String::new() })
            }
        };
        if a.visible || a.full.is_some() { toast(a, &text) } else { notify(a, "Speed test", &text) }
        end_tests(a);
    } else {
        refresh(a);
        slint::Timer::single_shot(Duration::from_millis(1500), || app(next_test));
    }
}

/// The last one is done, or the rest was called off: what ran before runs again, with its own context.
fn end_tests(a: &mut App) {
    a.tests.waiting.clear();
    if std::mem::take(&mut a.tests.was_up) && a.server == Server::Down && a.op.is_none() && !a.halted {
        begin(a, Op::Restart);
    } else {
        refresh(a);
    }
    kick(a);
}

/// The buttons of the benchmark list (Settings › Models).
fn test_action(a: &mut App, what: &str, id: &str) {
    let models: Vec<String> = model_rows(a).iter().map(|m| m.name.to_string()).collect();
    match what {
        "pick" => {
            if !a.tests.picked.remove(id) {
                a.tests.picked.insert(id.into());
            }
        }
        "all" => a.tests.picked = models.into_iter().collect(),
        "none" => a.tests.picked.clear(),
        // never tested, or set up differently since
        "new" => a.tests.picked = models.into_iter().filter(|m| !tested(&a.settings, m).is_some_and(|(_, fresh)| fresh)).collect(),
        "run" => {
            // in the list's order, the one in use last: it's then started again right after
            let mut ids: Vec<String> = models.into_iter().filter(|m| a.tests.picked.contains(m)).collect();
            ids.sort_by_key(|m| *m == a.paths.preset);
            speed_test(a, ids);
            return;
        }
        "stop" => {
            a.tests.queue.clear();
            a.tests.total = a.tests.done + 1;
            if a.op != Some(Op::Test) {
                end_tests(a);
                return;
            }
        }
        _ => {}
    }
    refresh(a);
}

/// Strata's own idle time, for a launch of this preset.
fn strata_idle(a: &App, preset: &str) -> Vec<String> {
    match a.settings.idle_min_of(preset) {
        Some(m) => vec!["--set".into(), format!("idle-unload={}", m as u64 * 60)],
        None => vec![],
    }
}

/// Start Strata's server with this preset, without the model when `lazy`. One start at a time: a second one waits, and
/// finds it up.
fn strata_start(cmd: &std::path::Path, cfg: &std::path::Path, preset: &str, port: u16, more: &[String], logs: &std::path::Path, lazy: bool) -> Result<(), (String, String)> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    if strata::health(port) != Server::Down {
        // left up with another preset (the default model's, on standby)
        let Some(other) = strata::models(port).iter().find_map(|m| preset_of(m)).filter(|p| p != preset) else { return Ok(()) };
        strata::run(cmd, &["launch", "--stop", "--preset", &other], logs, "stop");
    }
    let launch = || -> Result<(), (String, String)> {
        let mut args = vec!["launch", "--preset", preset, "--no-tui"];
        args.extend(more.iter().map(String::as_str));
        let (ok, last) = strata::run(cmd, &args, logs, "start");
        if ok || strata::health(port) != Server::Down { Ok(()) } else { Err(("The model didn't start".into(), last)) }
    };
    if !lazy {
        return launch();
    }
    // Strata's own "start without loading the model" setting, switched on for this one start and then put back.
    match strata::set_config_key(cfg, "lazy_load", Some(serde_json::Value::Bool(true))) {
        Ok(prev) => {
            let r = launch();
            if let Err(e) = strata::set_config_key(cfg, "lazy_load", prev) {
                log(&format!("couldn't restore lazy_load: {e}"));
            }
            r
        }
        Err(e) => {
            log(&format!("lazy start unavailable ({e}): starting, then unloading"));
            launch()?;
            strata::unload(port).map_err(|e| ("Couldn't unload".into(), e))
        }
    }
}

/// The preset whose model Strata calls this.
fn preset_of(model: &str) -> Option<String> {
    let dir = win::strata_data()?.join("launch");
    std::fs::read_dir(dir).ok()?.flatten().filter_map(|e| Some(e.file_name().to_str()?.strip_suffix(".json")?.to_string()))
        .find(|p| strata_model_name(p).as_deref() == Some(model))
}

/// Strata's server starts without the model, which loads with the first request.
fn starts_empty(a: &App) -> bool {
    !a.settings.load_on_start || (a.settings.is_default(&a.paths.preset) && !a.settings.stays(&a.paths.preset))
}

/// The user freed the card: the default model waits until a text model is asked for again.
fn by_hand() {
    if let Some(h) = gateway::hub() {
        h.park(true);
    }
}

fn finish(a: &mut App, op: Op, result: Result<(), (String, String)>) {
    let quiet = std::mem::take(&mut a.quiet);
    log(&format!("finish {op:?}: {}", match &result { Ok(_) => "ok".to_string(), Err((t, e)) => format!("{t}: {e}") }));
    a.op = None;
    let lazy = starts_empty(a);
    match result {
        Ok(()) => {
            a.server = match op {
                Op::Stop => Server::Down,
                Op::Unload if a.paths.own.is_some() => Server::Down,
                Op::Boot if a.paths.own.is_some() && lazy => Server::Down,
                _ if a.paths.engine() == Engine::Basalt => Server::Ready, // its start waits for that
                _ if a.paths.own.is_some() => Server::Unloaded, // loading; the poller sees it ready
                Op::Unload => Server::Unloaded,
                Op::Start | Op::Boot | Op::Restart | Op::Switch if lazy => Server::Unloaded,
                _ => Server::Ready,
            };
            if matches!(op, Op::Start | Op::Boot | Op::Restart | Op::Switch) && a.paths.own.is_none() {
                load_presets(a, true); // the preset's context may have changed
            }
            if !a.visible && !quiet && !gateway::hub().is_some_and(|h| h.coming_back()) {
                let port = a.paths.port;
                match op {
                    Op::Start if lazy => notify(a, "The model server is running", &format!("On port {port}. The model loads on the first request.")),
                    Op::Start => notify(a, "The model is ready", &format!("Serving on http://127.0.0.1:{port}")),
                    Op::Restart => notify(a, "The model restarted", "Running again."),
                    Op::Switch => notify(a, "Model switched", &format!("Now running {}.", a.settings.model_label(&a.paths.preset))),
                    Op::Stop => notify(a, "The model stopped", "The server is down and VRAM is free."),
                    Op::Unload => notify(a, "Model unloaded", "VRAM is free. The next request loads the model again."),
                    Op::Load => notify(a, "Model loaded", "It's in VRAM."),
                    Op::Boot | Op::Test => {} // quiet at sign-in
                }
            }
            if op == Op::Start && a.settings.open_opencode_after_start {
                open_opencode(a);
            }
        }
        Err((title, text)) => match op {
            Op::Unload | Op::Load => {
                if a.visible {
                    toast(a, &text);
                } else {
                    notify(a, &title, &text);
                }
            }
            _ => {
                notify(a, &title, &text);
                a.error = Some((title, text));
            }
        },
    }
    if a.op.is_none() && matches!(op, Op::Stop | Op::Unload) {
        app_ctx_over(a);
    }
    refresh(a);
    kick(a);
}

/// The user's words for the states (Settings › Tray).
fn set_words(b: &Bridge, s: &Settings) {
    b.set_word_ready(s.status_word("ready").into());
    b.set_word_unloaded(s.status_word("unloaded").into());
    b.set_word_loading(s.status_word("loading").into());
    b.set_word_working(s.status_word("working").into());
    b.set_word_down(s.status_word("down").into());
}

/// The guide's pages, once for each window (and again when the gateway's address changes).
fn set_guide(b: &Bridge, url: &str) {
    if b.get_guide_for() == url && b.get_guide().row_count() > 0 {
        return;
    }
    b.set_guide_for(url.into());
    b.set_guide(ModelRc::new(VecModel::from(
        guide::pages(url)
            .into_iter()
            .map(|p| GuidePage {
                title: p.title.into(),
                blocks: ModelRc::new(VecModel::from(
                    p.blocks.into_iter().map(|b| GuideBlock { kind: b.kind.into(), mark: b.mark.into(), lead: b.lead.into(), text: b.text.into() }).collect::<Vec<_>>(),
                )),
            })
            .collect::<Vec<_>>(),
    )));
}

fn open_opencode(a: &App) {
    if a.paths.opencode.is_file() {
        win::shell_open_path(&a.paths.opencode);
    }
}

fn action(a: &mut App, name: &str) {
    match name {
        "start" => {
            if a.halted {
                resume(a);
            }
            begin(a, Op::Start)
        }
        "halt" => {
            a.halted = true;
            if let Some(h) = gateway::hub() {
                let h = h.clone();
                std::thread::spawn(move || h.stop_everything());
            }
            if a.server != Server::Down || a.op.is_some() {
                begin(a, Op::Stop);
            }
            sync_sharing(a);
            log("keep offline: on (everything stopped, gateway closed)");
            toast(a, "Offline. Nothing starts until you turn this off.");
        }
        "resume" => {
            resume(a);
            toast(a, "Keep offline is off: apps can start models again");
        }
        #[cfg(all(feature = "self-test", windows))]
        "self-test" => self_test(a),
        // every model without a result yet
        "benchmark" => {
            test_action(a, "new", "");
            test_action(a, "run", "");
        }
        "two-pause" => pause_sharing(a, !a.settings.two_paused), // the tray icon's menu
        "speed-test" => {
            let id = a.paths.preset.clone();
            if !id.is_empty() {
                speed_test(a, vec![id]);
            }
        }
        "stop" => {
            begin(a, Op::Stop);
            by_hand();
        }
        "restart" => {
            a.app_ctx = None; // the user's own context again
            begin(a, Op::Restart)
        }
        "unload" => {
            begin(a, Op::Unload);
            by_hand();
        }
        "load" => begin(a, Op::Load),
        "panel" => {
            if !a.visible {
                show_panel(a, None);
            }
        }
        "chat" => {
            if a.paths.chat.is_file() {
                win::shell_run(&a.paths.chat, "");
                hide_if_transient(a);
            } else {
                toast(a, if cfg!(windows) { "QwkChat.exe isn't next to the tray" } else { "QwkChat isn't installed" });
            }
        }
        "opencode" => {
            open_opencode(a);
            hide_if_transient(a);
        }
        "web" => {
            win::shell_open(&format!("http://127.0.0.1:{}/", a.paths.port));
            hide_if_transient(a);
        }
        "copy" => {
            // the gateway reaches every model; the model's own server only itself, and only while it runs
            let url = gateway_url();
            win::copy_text(a.tray.hwnd, &if url.is_empty() { format!("http://127.0.0.1:{}/v1", a.paths.port) } else { url });
            toast(a, "Copied API address");
        }
        "get" => get_ui::open(a),
        "welcome" => {
            a.welcome = Welcome::new(&a.settings);
            open_full(a, Some("welcome"));
        }
        "opencode-connect" => {
            // Strata's own command writes OpenCode's config (it keeps a backup of the file it replaces).
            // With the gateway on, OpenCode goes through it, so a request starts or switches the model as needed.
            let url = gateway_url();
            let mut args: Vec<String> = vec!["connect".into(), "opencode".into(), "--write".into(), "--yes".into()];
            if !url.is_empty() {
                let preset = if a.paths.own.is_some() { a.presets.first().map(|p| p.name.clone()).unwrap_or_default() } else { a.paths.preset.clone() };
                let ctx = a.settings.model_ctx.get(&preset).copied().or_else(|| a.presets.iter().find(|p| p.name == preset).and_then(|p| p.ctx)).unwrap_or(65536);
                args.extend(["--url".into(), url.trim_end_matches("/v1").to_string(), "--preset".into(), preset.clone(), "--context".into(), ctx.to_string()]);
                if let Some(m) = strata_model_name(&preset) {
                    args.extend(["--model".into(), m]);
                }
            } else if a.server == Server::Down || a.paths.own.is_some() {
                toast(a, "Start a Strata model first");
                return;
            }
            let via_gateway = !url.is_empty();
            let strata_cmd = a.paths.strata.clone();
            let log_dir = a.paths.log_dir.clone();
            std::thread::spawn(move || {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let (ok, last) = strata::run(&strata_cmd, &refs, &log_dir, "connect");
                later(move |a| {
                    log(&format!("strata connect opencode: {} {last}", if ok { "ok" } else { "failed" }));
                    toast(a, if !ok { "Couldn't update OpenCode (see the log)" } else if via_gateway { "OpenCode now goes through the gateway" } else { "OpenCode now uses this port" });
                });
            });
        }
        "full-settings" | "settings" => {
            open_full(a, None);
            return;
        }
        k if k.starts_with("full:") => {
            open_full(a, Some(&k["full:".len()..]));
            return;
        }
        "folder-jan" => {
            let Some(dir) = a.jan_dir.clone() else { return };
            add_folder(a, dir);
        }
        "folder-add" => {
            pick(a, |parent| win::pick_folder(parent, "Use the GGUF models in this folder"), |a, dir| {
                add_folder(a, dir);
                pick_first_model(a);
            });
            return;
        }
        "open-packs" => {
            let _ = std::fs::create_dir_all(&a.settings.packs_dir);
            win::shell_open_path(&a.settings.packs_dir);
        }
        "reload-packs" => {
            reload_packs(a);
            toast(a, "Packs reloaded");
        }
        "open-output" => {
            let d = a.settings.output_dir.clone();
            let _ = std::fs::create_dir_all(&d);
            win::shell_open_path(&d);
            hide_if_transient(a);
        }
        "copy-direct" => {
            win::copy_text(a.tray.hwnd, &format!("http://127.0.0.1:{}/v1", a.settings.strata_port));
            toast(a, "Copied");
        }
        "guide" => {
            open_full(a, Some("guide"));
            each_bridge(a, |b| b.set_guide_page(0));
        }
        // the pages about everything else than using the app, for people who want to know more, or their LLM
        "docs" => {
            let folder = a.paths.settings.with_file_name("docs");
            let url = gateway_url();
            if folder.join("README.md").is_file() {
                win::shell_open_path(&folder);
            } else if url.is_empty() {
                toast(a, "Turn on the gateway first (Settings › Extensions)");
            } else {
                win::shell_open(&format!("{}/docs", url.trim_end_matches("/v1")));
            }
        }
        "lost-folder" | "app-folder" => {
            if let Some(dir) = a.paths.settings.parent() {
                win::shell_open_path(dir);
            }
        }
        "lost-ok" => {
            a.ui.global::<Bridge>().set_lost("".into());
            refresh(a);
        }
        "copy-gateway" => {
            let url = gateway_url();
            if !url.is_empty() {
                win::copy_text(a.tray.hwnd, &url);
                toast(a, "Copied");
            }
        }
        "claude-desktop" => {
            #[cfg(unix)]
            let exe = config::launcher(&a.paths.exe);
            #[cfg(windows)]
            let exe = a.paths.exe.clone();
            match claude_add_mcp(&exe) {
                Ok(()) => {
                    log("added the local-models MCP server to Claude Desktop's config");
                    toast(a, "Added. Restart Claude Desktop to use it.");
                }
                Err(e) => toast(a, &format!("Couldn't add it: {e}")),
            }
            refresh(a);
        }
        "copy-tailnet" | "copy-lan" => {
            let url = if name == "copy-lan" { a.lan.as_ref().map(|l| l.url()) } else { a.tailnet_name.as_ref().map(|n| format!("http://{n}:{}/v1", share_port(a))) };
            if let Some(url) = url {
                win::copy_text(a.tray.hwnd, &url);
                toast(a, "Copied");
            }
        }
        "logs" => {
            win::shell_open_path(&a.paths.log_dir);
            hide_if_transient(a);
        }
        "log" => {
            let newest = ["last-start.log", "last-stop.log", "llama.log", "basalt.log"]
                .iter()
                .map(|n| a.paths.log_dir.join(n))
                .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
                .max();
            match newest {
                Some((_, p)) => win::shell_open_path(&p),
                None => win::shell_open_path(&a.paths.log_dir),
            }
            hide_if_transient(a);
        }
        "minimize" => shrink(a),
        "collapse" => {
            // the logo: shrink to the widget with its logo where this one is (letting go after a drag isn't a click)
            if a.moved_at.elapsed() > Duration::from_millis(400) {
                shrink(a);
            }
        }
        "expand" => {
            // (letting go after dragging the widget isn't a click)
            if a.moved_at.elapsed() > Duration::from_millis(400) {
                expand(a);
            }
        }
        "models" => load_presets(a, false),
        "resetpos" => {
            a.settings.panel_pos = None;
            a.settings.save(&a.paths.settings);
            if a.visible {
                place(a);
            }
            refresh(a);
        }
        "autostart" => {
            let on = !config::autostart_enabled();
            toggle(a, "autostart", on);
        }
        "update" => update_clicked(a),
        // QwkChat's button (`--updates`): show the card and look, but never install without a click there
        "updates" => {
            open_full(a, Some("general"));
            if matches!(update::click(), update::Click::Check) {
                update_clicked(a);
            }
        }
        "quit" => {
            get_ui::end(a);
            addons::end();
            if let Some(h) = gateway::hub() {
                h.shutdown(); // the voice and image servers the tray started
            }
            if let Some(p) = a.settings.two_served.take() {
                if let Err(e) = share::pass_off(p) {
                    log(&format!("couldn't stop Tailscale passing on {p}: {e}"));
                }
            }
            // sharing runs only while the tray does: take back Tailscale's forwarding (the LAN forwarder stops with the tray)
            for p in std::mem::take(&mut a.settings.tailnet_served) {
                if let Err(e) = share::serve_off(p) {
                    log(&format!("couldn't stop tailnet sharing on {p}: {e}"));
                }
            }
            a.settings.save(&a.paths.settings);
            hide_panel(a);
            a.tray.remove();
            let _ = slint::quit_event_loop();
        }
        _ => {}
    }
}

/// The Updates card's button: check, open the download page, or download and run the new installer.
fn update_clicked(a: &mut App) {
    let redraw = || later(refresh);
    match update::click() {
        update::Click::Check => update::check(a.paths.chat.clone(), redraw),
        update::Click::Page(url) => win::shell_open(&url),
        update::Click::Download(m) => update::download(m, |setup| later(move |a| install_update(a, &setup)), redraw),
    }
    refresh(a);
}

/// Close the tray and let the installer replace it; it starts the new one when it's done.
fn install_update(a: &mut App, setup: &std::path::Path) {
    let chat = update::chat(&a.paths.chat);
    if chat == update::Chat::Public && update::in_use(&a.paths.chat) {
        update::say("Close QwkChat, then click Update again.");
        return refresh(a);
    }
    // Setup refuses to go on while this is held
    win::release_instance();
    match std::process::Command::new(setup).args(update::setup_args(chat)).spawn() {
        Ok(_) => action(a, "quit"),
        Err(e) => {
            win::single_instance();
            update::say(&format!("Couldn't start the installer: {e}"));
            refresh(a);
        }
    }
}

fn toggle(a: &mut App, name: &str, on: bool) {
    if let Some((id, key)) = name.strip_prefix("addon:").and_then(|n| n.split_once(':')) {
        match (key, on) {
            ("", true) => a.addon_ask = Some(id.to_string()).filter(|_| a.addons.iter().any(|x| x.id == id && x.error.is_none())),
            ("", false) => {
                a.addon_ask = None;
                if let Some(g) = a.settings.addons.get_mut(id).filter(|g| g.on) {
                    g.on = false;
                    log(&format!("add-on {id}: off"));
                    a.settings.save(&a.paths.settings);
                    sync_addons(a);
                }
            }
            _ => addons::toggle(id, key, on),
        }
        refresh(a);
        return;
    }
    let s = &mut a.settings;
    match name {
        "opencode" => s.open_opencode_after_start = on,
        "mcp" => s.mcp_enabled = on,
        "one-app" => s.one_app = on,
        "apps-ctx" => s.apps_ctx = on,
        "share-usage" => s.share_usage = on,
        "ollama" => s.ollama = Some(on),
        k if k.starts_with("ext-") => {
            let key = &k[4..];
            s.set_ext(key, on);
            if key == "gateway" && !on {
                // what needs the gateway goes with it
                s.set_ext("services", false);
                s.set_ext("mcp", false);
                s.set_ext("two", false);
            }
            if key == "folders" && on {
                s.set_ext("llama", true); // model folders run through llama.cpp
            }
            if key == "llama" && !on {
                s.set_ext("folders", false);
            }
            if key == "hotspot" {
                // back on: its kept item and widget reading may take slots from what was added while off
                s.fit_caps();
            }
            // its panel item and widget reading stay in the settings, hidden while the module is off
            log(&format!("extension {key}: {}", if on { "on" } else { "off" }));
            a.settings.save(&a.paths.settings);
            apply_extensions(a);
            refresh(a);
            if key == "hotspot" || key == "cputemp" {
                kick(a);
            }
            return;
        }
        "notify" => s.notifications = on,
        "signin" => s.start_qwen_at_signin = on,
        "loadonstart" => s.load_on_start = on,
        "closeonblur" => s.close_on_blur = on,
        "persist" => {
            s.close_on_blur = !on;
            if !on && a.mini {
                expand(a);
            }
        }
        "miniwidget" => {
            a.settings.mini_widget = on;
            if !on && a.mini {
                expand(a);
            }
        }
        "movable" => s.movable = on,
        "share-tailnet" => s.share_tailnet = on,
        "share-lan" => s.share_lan = on,
        "two-tailnet" => {
            s.two_tailnet = on;
            a.two_failed = None;
        }
        "two-lan" => s.two_lan = on,
        "two-use" => s.set_two_use(on),
        "two-keep" => s.two_keep = on,
        "two-wait" => s.two_wait = on,
        "two-fallback" => s.two_fallback = on,
        "miniblur" => s.mini_on_blur = on,
        "memalert" => s.memory_alert = on,
        "slowalert" => s.slowdown_alert = on,
        "autostart" => {
            config::set_autostart(&a.paths.exe, on);
            log(&format!("start at sign-in: {on}"));
        }
        _ => return,
    }
    a.settings.save(&a.paths.settings);
    if name.starts_with("share-") {
        log(&format!("{name}: {on}"));
        sync_sharing(a);
    }
    if name == "movable" && a.visible {
        place(a);
    }
    refresh(a);
}

fn choose(a: &mut App, kind: &str, value: &str) {
    if kind == "model-ctx-text" {
        let (id, text) = value.split_once('|').unwrap_or((value, ""));
        let Some(c) = parse_ctx(text) else {
            toast(a, "Type a size like 40K, 100000 or 1M");
            return;
        };
        let max = model_rows(a).iter().find(|m| m.name.as_str() == id).map(|m| m.max_ctx).unwrap_or(0);
        let c = if max > 0 { c.min(max as u32) } else { c };
        return choose(a, "model-ctx", &format!("{id}|{c}"));
    }
    if let Some(what) = kind.strip_prefix("welcome-") {
        return welcome_action(a, what, value);
    }
    if kind == "model-folder" {
        let Some(m) = model_rows(a).into_iter().find(|m| m.name.as_str() == value) else { return };
        let file = PathBuf::from(if m.external { m.start_file.as_str() } else { m.path.as_str() });
        if file.exists() {
            win::show_file(&file);
        } else {
            toast(a, &format!("It isn't there any more: {}", file.display()));
        }
        return;
    }
    if let Some(what) = kind.strip_prefix("get-") {
        return get_ui::act(a, what, value);
    }
    if let Some(what) = kind.strip_prefix("setup-") {
        return setup_action(a, what, value);
    }
    let before = PanelSetup::of(&a.settings);
    if kind == "two-share" {
        let ids: Vec<String> = shared_models(a).iter().map(|m| m.key.to_string()).collect();
        a.settings.two_choose(value, &ids);
        if let Some(h) = gateway::hub() {
            h.set_settings(&a.settings);
            h.drop_unshared();
        }
        a.settings.save(&a.paths.settings);
        return refresh(a);
    }
    let s = &mut a.settings;
    match kind {
        // Settings › Panel's editor
        "edit-sel" => {
            fill_editor(a);
            return;
        }
        "edit-nudge" => {
            let (key, step) = value.split_once('|').unwrap_or((value, "1"));
            let now = arrange::Arrangement::of(s);
            let (zone, at) = now.find(key);
            let to = at as i32 + step.parse::<i32>().unwrap_or(1);
            if zone == arrange::Zone::Shelf || to < 0 {
                return;
            }
            now.moved(key, zone, to as usize, &arrange::Style::of(s)).save_to(s);
        }
        "edit-hide" => arrange::Arrangement::of(s).moved(value, arrange::Zone::Shelf, 0, &arrange::Style::of(s)).save_to(s),
        "edit-add" => match value.strip_prefix(arrange::BTN) {
            Some(b) if s.buttons.len() < 2 => s.buttons.push(b.to_string()),
            Some(_) => {
                toast(a, "Two buttons fit: drag it onto the one to replace");
                return;
            }
            None => {
                let n = s.items.len();
                edit_items(s, "add", value);
                if s.items.len() == n {
                    toast(a, "No room: drag it onto the one to replace");
                    return;
                }
            }
        },
        "edit-reset" => {
            let d = Settings::default();
            (s.items, s.buttons, s.bar_style, s.small_style, s.bar_split) = (d.items, d.buttons, d.bar_style, d.small_style, d.bar_split);
            s.fit_caps();
        }
        "edit-undo" => {
            let Some(p) = a.edit_undo.pop() else { return };
            p.put(&mut a.settings);
            a.settings.save(&a.paths.settings);
            refresh(a);
            return;
        }
        "small" => s.small_style = value.to_string(),
        "barsplit" => s.bar_split = value == "on",
        "statusword" => {
            let Some((state, word)) = value.split_once('|') else { return };
            s.status_words.insert(state.to_string(), word.to_string());
        }
        "port" => {
            set_port(a, value);
            return;
        }
        "pack-on" | "pack-remove" => {
            let file = PathBuf::from(value);
            let r = if kind == "pack-on" { packs::toggle(&file).map(drop) } else { packs::remove(&file) };
            match r {
                Ok(()) => log(&format!("pack {}: {}", if kind == "pack-on" { "switched" } else { "removed" }, file.display())),
                Err(e) => toast(a, &format!("Couldn't change it: {e}")),
            }
            reload_packs(a);
            return;
        }
        "mcp-model" => {
            if let Some(i) = s.mcp_models.iter().position(|m| m == value) {
                s.mcp_models.remove(i);
            } else {
                s.mcp_models.push(value.to_string());
            }
        }
        "default-voice" => s.default_voice = value.to_string(),
        "default-image" => s.default_image = value.to_string(),
        "app-changed" => {
            a.app_test = (String::new(), 0, String::new());
            refresh(a);
            return;
        }
        "app-test" => {
            let (kind, addr) = value.split_once('|').unwrap_or((value, ""));
            let what = value.to_string();
            match image_apps::parse_address(addr) {
                Err(e) => a.app_test = (e, 3, what),
                Ok(port) if port == a.settings.gateway_port => a.app_test = ("That's this app's own address".into(), 3, what),
                Ok(port) => {
                    a.app_test = ("Testing…".into(), 1, what.clone());
                    let kind = kind.to_string();
                    std::thread::spawn(move || {
                        let r = image_apps::test(&kind, port);
                        later(move |a| {
                            if a.app_test.2 == what {
                                a.app_test = match r { Ok(t) => (t, 2, what), Err(e) => (e, 3, what) };
                                refresh(a);
                            }
                        });
                    });
                }
            }
            refresh(a);
            return;
        }
        "app-add" => {
            let (kind, addr) = value.split_once('|').unwrap_or((value, ""));
            let Ok(port) = image_apps::parse_address(addr) else { return };
            if a.app_test.1 != 2 || a.app_test.2 != value {
                return; // only what was tested
            }
            if a.settings.services.iter().any(|v| v.port == port) {
                a.app_test = ("That one is already added".into(), 3, value.to_string());
                refresh(a);
                return;
            }
            let base = match kind { image_apps::COMFY => "comfyui", image_apps::SWARM => "swarmui", _ => "images" };
            let taken = |id: &str| packs::load(&a.settings.packs_dir).iter().any(|p| p.parsed.as_ref().is_some_and(|v| v.id == id));
            let id = std::iter::once(base.to_string()).chain((2..).map(|n| format!("{base}-{n}"))).find(|i| !taken(i)).unwrap_or_default();
            let v = config::Service {
                id: id.clone(), label: image_apps::name_of(kind).into(), description: format!("{}, at port {port}", image_apps::name_of(kind)), kind: "image".into(),
                backend: kind.into(), port, vram_gb: 8.0, ram_gb: 4.0, large: true, external: true, start_file: std::mem::take(&mut a.app_start), ..Default::default()
            };
            match packs::save(&a.settings.packs_dir, &v) {
                Ok(()) => {
                    log(&format!("image app added: {id} at port {port}"));
                    toast(a, &format!("{} added", v.label));
                }
                Err(e) => {
                    toast(a, &format!("Couldn't add it: {e}"));
                    return;
                }
            }
            a.app_test = (String::new(), 0, String::new());
            for x in ["gateway", "services"] {
                if !a.settings.ext(x) {
                    toggle(a, &format!("ext-{x}"), true);
                }
            }
            a.settings.save(&a.paths.settings);
            reload_packs(a);
            return;
        }
        "mcp-images" => s.mcp_images = value.to_string(),
        "folder-remove" => {
            let dir = PathBuf::from(value);
            s.model_folders.retain(|d| *d != dir);
            let removed = folders::drop_folder(s, &dir);
            log(&format!("model folder removed: {value} ({removed} models)"));
        }
        "folder-scan" => {
            let (added, removed) = folders::scan_folder(s, &PathBuf::from(value));
            log(&format!("model folder scanned: {value} ({added} new, {removed} gone)"));
            toast(a, &format!("{added} new, {removed} gone"));
        }
        "mtab" => {
            a.mtab = value.to_string();
            refresh(a);
            return;
        }
        // off | server | client
        "two-mode" => {
            log(&format!("multi-device sharing: {value}"));
            if value == "off" {
                return toggle(a, "ext-two", false);
            }
            // "server" is the default: it uses the other one too, until that's turned off
            if value == "client" || !s.two_lend {
                s.set_two_mode(if value == "client" { value } else { "both" });
            }
            if !s.ext("two") {
                return toggle(a, "ext-two", true);
            }
            if let Some(h) = gateway::hub() {
                h.set_settings(s);
                if !s.two_lend {
                    h.free_from_guest();
                }
            }
        }
        "two-first" => s.two_first = value.to_string(),
        "two-quiet" => s.two_quiet_min = value.parse::<u32>().unwrap_or(1).clamp(1, 240),
        "two-send" => s.two_send = value.to_string(),
        "two-pause" => return pause_sharing(a, value == "on"),
        "two-invite" | "two-cancel" | "two-unpair" => {
            a.two_msg.clear();
            if let Some(h) = gateway::hub() {
                match kind {
                    "two-invite" => h.two_invite(),
                    "two-cancel" => h.two_no_invite(),
                    _ => a.two_msg = h.two_unpair().err().unwrap_or_default(),
                }
            }
            refresh(a);
            return;
        }
        "two-join" => {
            let (addr, code) = value.split_once('|').map(|(x, y)| (x.to_string(), y.to_string())).unwrap_or_default();
            let Some(h) = gateway::hub().filter(|_| !a.two_joining) else { return };
            a.two_joining = true;
            a.two_msg.clear();
            std::thread::spawn(move || {
                let r = h.two_join(&addr, &code);
                later(move |a| {
                    a.two_joining = false;
                    match r {
                        Ok(name) => toast(a, &format!("Paired with {name}")),
                        Err(e) => a.two_msg = e,
                    }
                    refresh(a);
                });
            });
            refresh(a);
            return;
        }
        "hold" => s.hold_secs = value.parse::<u32>().unwrap_or(60).min(600),
        "let-in" => {
            if let (Some(h), Ok(n)) = (gateway::hub(), value.parse()) {
                h.let_in(n);
            }
            refresh(a);
            return;
        }
        // "id|auto" / "id|keep" / "id|manual"
        "policy" => {
            if let Some((id, p)) = value.split_once('|') {
                // a text model kept loaded is the default one, and there's only one
                if p == "keep" && !s.services.iter().any(|v| v.id == id) {
                    s.set_default(id);
                    if let Some(h) = gateway::hub() {
                        h.park(false);
                    }
                }
                if p == "auto" { s.policy.remove(id); } else { s.policy.insert(id.to_string(), p.to_string()); }
            }
        }
        // ("": none)
        "default-model" => {
            s.set_default(value);
            if let Some(h) = gateway::hub() {
                h.park(false);
            }
        }
        "default-rest" => {
            s.default_rest = value.to_string();
            if let Some(h) = gateway::hub() {
                h.park(false);
            }
        }
        "model-sort" => s.model_sort = value.to_string(),
        "default-back" => s.default_back_min = value.parse::<u32>().unwrap_or(5).clamp(1, 600),
        // the "large" mark: a service's own, a text model's in `large`
        "large" => {
            if let Some(v) = s.services.iter_mut().find(|v| v.id == value) {
                v.large = !v.large;
                let _ = packs::save(&s.packs_dir, v);
            } else {
                let now = text_models(a).iter().find(|m| m.id == value).map(|m| m.large).unwrap_or(true);
                a.settings.large.insert(value.to_string(), !now);
            }
        }
        "idle" => {
            if let Some((id, m)) = value.split_once('|') {
                s.idle_min.insert(id.to_string(), m.parse().unwrap_or(10));
            }
        }
        "experts" => {
            if let Some((id, n)) = value.split_once('|') {
                if let Some(v) = s.services.iter_mut().find(|v| v.id == id) {
                    v.cpu_expert_layers = n.parse().unwrap_or(v.cpu_expert_layers);
                    let _ = packs::save(&s.packs_dir, v);
                }
            }
        }
        // the file that starts an image app: picked, or none again
        "svc-start-file" | "svc-start-none" => {
            if kind == "svc-start-none" {
                return set_start_file(a, value, PathBuf::new());
            }
            let now = if value.is_empty() { Some(&a.app_start) } else { a.settings.services.iter().find(|v| v.id == value).map(|v| &v.start_file) };
            let dir = win::first_dir(&[now.and_then(|f| f.parent()).unwrap_or("".as_ref()), &a.settings.pick_dir]);
            let id = value.to_string();
            pick(a, move |parent| win::pick_file(parent, win::START_FILES, &dir), move |a, f| {
                remember_dir(a, &f);
                set_start_file(a, &id, f);
            });
            return;
        }
        "svc-load" | "svc-unload" => {
            let Some(h) = gateway::hub() else { return };
            let id = value.to_string();
            toast(a, &format!("{} {}…", if kind == "svc-load" { "Loading" } else { "Unloading" }, a.settings.model_label(&id)));
            let done = move |r: Result<(), String>| later(move |a| {
                if let Err(e) = r {
                    toast(a, &e);
                }
                refresh(a);
            });
            if kind == "svc-load" { h.load_in_background(&id, done) } else { h.unload_in_background(&id, done) }
            return;
        }
        "blur" => {
            // when the panel loses focus: close it, leave it on top, or shrink it to the widget (which turns the widget on)
            s.close_on_blur = value == "close";
            s.mini_on_blur = value == "mini";
            if value == "mini" {
                s.mini_widget = true;
            }
            if value == "close" && a.mini {
                expand(a);
            }
        }
        "minishape" => s.mini_shape = value.to_string(),
        "miniform" => s.mini_form = value.to_string(),
        "minilogo" => s.mini_logo = value.to_string(),
        "button" => {
            if let Some(i) = s.buttons.iter().position(|k| k == value) {
                s.buttons.remove(i);
            } else if s.buttons.len() < 2 {
                s.buttons.push(value.to_string());
            }
        }
        "ministat" => {
            if !s.shows(value) {
                return;
            }
            if let Some(i) = s.mini_stats.iter().position(|k| k == value) {
                s.mini_stats.remove(i);
            } else if s.mini_stats.iter().filter(|k| s.shows(k)).count() < 2 {
                s.mini_stats.push(value.to_string());
            }
        }
        "model" => {
            switch_model(a, value, None);
            return;
        }
        "barstyle" => {
            s.bar_style = value.to_string();
            s.fit_caps();
        }
        "item-other" => {
            let (key, other) = value.split_once('|').unwrap_or((value, ""));
            if let Some(i) = s.items.iter_mut().find(|i| i.key == key) {
                i.other = other.to_string();
            }
        }
        k if k.starts_with("item-") => {
            edit_items(s, &k[5..], value);
            if k == "item-remove" {
                each_bridge(a, |b| b.set_item_sel("".into()));
            }
        }
        "icon" => s.icon_style = value.to_string(),
        "pie" => s.pie_metric = value.to_string(),
        "mempct" => s.memory_alert_pct = value.parse().unwrap_or(90),
        "model-sel" => {
            // (the panel has a selection of its own)
            if let Some(w) = &a.full {
                w.global::<Bridge>().set_model_sel(value.into());
            }
            each_bridge(a, |b| b.set_naming("".into()));
            refresh(a);
            return;
        }
        // a model clicked in the quick settings: its page in the panel
        "quick-sel" => {
            let b = a.ui.global::<Bridge>();
            b.set_model_sel(value.into());
            b.set_naming("".into());
            refresh(a);
            return;
        }
        "llama-add" => {
            // beside a model that's already there, or where the last file came from
            let model = a.settings.llama_models.last().and_then(|m| m.gguf.parent()).unwrap_or("".as_ref());
            let dir = win::first_dir(&[&a.settings.pick_dir, model]);
            pick(a, move |parent| win::pick_file(parent, win::GGUF_FILES, &dir), |a, path| {
                remember_dir(a, &path);
                let name = add_llama_model(&mut a.settings, path);
                each_bridge(a, |b| b.set_model_sel(format!("{LLAMA_PREFIX}{name}").into()));
                a.settings.save(&a.paths.settings);
                refresh(a);
            });
            return;
        }
        "basalt-dir" => {
            pick(a, |parent| win::pick_folder(parent, "Basalt's folder (with bin and serve in it)"), |a, dir| {
                let Some(d) = basalt::folder(&dir) else {
                    toast(a, if cfg!(windows) { "There's no bin\\basalt.exe in that folder" } else { "There's no bin/basalt in that folder" });
                    return;
                };
                log(&format!("Basalt is in {}", d.display()));
                a.settings.basalt_dir = d;
                files::forget();
                basalt_restart(a);
                a.settings.save(&a.paths.settings);
                refresh(a);
            });
            return;
        }
        "basalt-add" => {
            let model = a.settings.basalt_models.last().and_then(|m| m.file.parent()).unwrap_or("".as_ref());
            let dir = win::first_dir(&[model, &a.settings.pick_dir]);
            pick(a, move |parent| win::pick_file(parent, win::BASALT_FILES, &dir).map(|p| { let _ = basalt::facts_now(&p); p }), |a, path| {
                remember_dir(a, &path);
                match add_basalt_model(&mut a.settings, path) {
                    Ok(name) => each_bridge(a, |b| b.set_model_sel(format!("{BASALT_PREFIX}{name}").into())),
                    Err(e) => return toast(a, &e),
                }
                a.settings.save(&a.paths.settings);
                refresh(a);
            });
            return;
        }
        "rename" => {
            let (id, name) = value.split_once('\n').unwrap_or((value, ""));
            let name = name.trim();
            let own = plain(id);
            if name.is_empty() || name == own {
                s.model_names.remove(id);
            } else {
                s.model_names.insert(id.to_string(), name.chars().take(60).collect());
            }
            log(&format!("model name: {id} -> {}", s.model_label(id)));
        }
        "open-text" => {
            if value.starts_with("http://") {
                win::shell_open(value);
            }
            return;
        }
        "addon-yes" => return addon_on(a, value),
        "cputemp" => return cpu_temperature(a, value),
        "addon-no" => {
            a.addon_ask = None;
            return refresh(a);
        }
        "addons-folder" => {
            let d = addons::dir(&a.paths.settings);
            let _ = std::fs::create_dir_all(&d);
            win::shell_open(&d.display().to_string());
            return;
        }
        "addons-look" => {
            a.addons = addons::load(&addons::dir(&a.paths.settings));
            sync_addons(a);
            toast(a, &match a.addons.len() {
                1 => "1 add-on found".into(),
                n => format!("{n} add-ons found"),
            });
            return refresh(a);
        }
        "copy-text" => {
            win::copy_text(a.tray.hwnd, value);
            toast(a, "Copied");
            return;
        }
        "speed-test" => {
            speed_test(a, vec![value.to_string()]);
            return;
        }
        k if k.starts_with("test-") => {
            test_action(a, &k["test-".len()..], value);
            return;
        }
        "model-hide" => {
            if let Some(i) = s.hidden_models.iter().position(|h| h == value) {
                s.hidden_models.remove(i);
            } else {
                s.hidden_models.push(value.to_string());
            }
        }
        "pin" => {
            if let Some(i) = s.pinned_models.iter().position(|p| p == value) {
                s.pinned_models.remove(i);
            } else {
                s.pinned_models.push(value.to_string());
            }
        }
        "pin-up" | "pin-down" => {
            if let Some(i) = s.pinned_models.iter().position(|p| p == value) {
                let j = if kind == "pin-up" { i.checked_sub(1) } else { (i + 1 < s.pinned_models.len()).then_some(i + 1) };
                if let Some(j) = j {
                    s.pinned_models.swap(i, j);
                }
            }
        }
        "move" | "folder-new" | "folder-rename" | "folder-delete" | "folder-up" | "folder-down" => {
            menu_folders_edit(a, kind, value);
            a.settings.save(&a.paths.settings);
            refresh(a);
            return;
        }
        "model-remove" => {
            let engine = Engine::of(value);
            if !engine.ends() {
                return;
            }
            if a.paths.preset == value {
                if a.server != Server::Down {
                    toast(a, "Stop it before removing it");
                    return;
                }
                a.settings.preset = first_model(a, Some(value));
                a.paths.use_model(&a.settings.preset.clone().unwrap_or_default(), &a.settings);
                set_backend(&a.paths);
                a.port.store(a.paths.port, Ordering::Relaxed);
            }
            a.settings.remove_model(value);
            each_bridge(a, |b| b.set_model_sel("".into()));
            log(&format!("{} model removed: {}", engine.name(), plain(value)));
        }
        // another entry for the same file, then its page
        "model-copy" => {
            let Some(new) = value.split_once('|').and_then(|(id, name)| a.settings.copy_model(id, name)) else {
                toast(a, "Give it a name first");
                return;
            };
            log(&format!("profile created: {} -> {new}", value.split('|').next().unwrap_or("")));
            toast(a, "Profile created: change its settings here");
            each_bridge(a, |b| b.set_model_sel(new.as_str().into()));
        }
        "model-ctx" | "model-moe" | "model-moe-layers" | "model-senses" | "model-senses-ram" | "model-compact" | "model-drafter" => {
            let (id, ctx) = value.split_once('|').unwrap_or((value, ""));
            let id = id.to_string();
            if let Some(name) = id.strip_prefix(LLAMA_PREFIX) {
                if let Some(m) = a.settings.llama_models.iter_mut().find(|m| m.name == name) {
                    if kind == "model-ctx" {
                        m.ctx = ctx.parse().unwrap_or(m.ctx);
                    } else if kind == "model-moe-layers" {
                        m.cpu_moe_layers = ctx.parse().unwrap_or(m.cpu_moe_layers);
                    } else if kind == "model-senses" {
                        let on = m.senses().is_some_and(|(_, on)| on);
                        m.set_senses(!on);
                    } else if kind == "model-senses-ram" {
                        let on = m.senses_in_ram();
                        m.set_senses_in_ram(!on);
                    } else {
                        m.cpu_moe = !m.cpu_moe;
                    }
                }
                if a.paths.preset == id {
                    a.paths.use_model(&id, &a.settings); // used from the next start
                    set_backend(&a.paths);
                }
            } else if Engine::of(&id) == Engine::Basalt {
                if let Some(m) = a.settings.basalt_models.iter_mut().find(|m| m.name == plain(&id)) {
                    match kind {
                        "model-ctx" => m.ctx = ctx.parse().unwrap_or(m.ctx),
                        "model-senses" => m.vision = !m.vision,
                        "model-compact" => m.kv = if m.kv == "compact" { String::new() } else { "compact".into() },
                        "model-drafter" => m.drafter = ctx.to_string(),
                        _ => return,
                    }
                }
                if a.paths.preset == id {
                    a.paths.use_model(&id, &a.settings); // used from the next start
                    set_backend(&a.paths);
                }
            } else if let Ok(c) = ctx.parse::<u32>() {
                // Strata: passed as --context at the preset's next start
                a.settings.model_ctx.insert(id.clone(), c);
            }
            if a.app_ctx.as_ref().is_some_and(|c| c.0 == id) && kind == "model-ctx" {
                a.app_ctx = None;
            }
            if a.paths.preset == id && a.server != Server::Down {
                a.restart_hint = Some(id);
            }
        }
        "thinking" => {
            s.thinking = (!value.is_empty()).then(|| value.to_string());
            apply_thinking(a);
            basalt_restart(a);
        }
        "thinkcap" => {
            s.thinking_cap = value.parse().unwrap_or(0);
            apply_thinking(a);
            basalt_restart(a);
        }
        _ => return,
    }
    remember_panel(a, before);
    a.settings.save(&a.paths.settings);
    refresh(a);
}

/// Ask for a file or folder with one of Windows' dialogs, then do `done` with it. The dialog has a thread of its own: on
/// the window's thread, everything would stand still until it's closed, clicks on the tray icon included.
fn pick(a: &mut App, ask: impl FnOnce(isize) -> Option<PathBuf> + Send + 'static, done: impl FnOnce(&mut App, PathBuf) + Send + 'static) {
    if a.picking {
        return;
    }
    a.picking = true;
    let parent = a.full.as_ref().map(|w| hwnd_of(w)).unwrap_or_else(|| hwnd_of(&a.ui));
    std::thread::spawn(move || {
        win::dialog_thread();
        let picked = ask(parent);
        later(move |a| {
            a.picking = false;
            if let Some(p) = picked {
                done(a, p);
            }
            stack_panel(a);
        });
    });
}

fn remember_dir(a: &mut App, file: &std::path::Path) {
    if let Some(d) = file.parent() {
        a.settings.pick_dir = d.to_path_buf();
        a.settings.save(&a.paths.settings);
    }
}

/// The file that starts an image app (`id`; "": the one being added).
fn set_start_file(a: &mut App, id: &str, file: PathBuf) {
    if id.is_empty() {
        a.app_start = file;
    } else {
        if let Some(v) = a.settings.services.iter_mut().find(|v| v.id == id) {
            v.start_file = file;
            let _ = packs::save(&a.settings.packs_dir, v);
        }
        push_gateway(a);
    }
    refresh(a);
}

/// Use the GGUF models in `dir`.
fn add_folder(a: &mut App, dir: PathBuf) {
    if !a.settings.model_folders.contains(&dir) {
        a.settings.model_folders.push(dir.clone());
    }
    let (added, _) = folders::scan_folder(&mut a.settings, &dir);
    log(&format!("model folder added: {} ({added} models)", dir.display()));
    toast(a, &format!("{added} model{} found", if added == 1 { "" } else { "s" }));
    a.settings.save(&a.paths.settings);
    refresh(a);
}

/// A picked GGUF becomes a llama.cpp model: named after the file, on a free port, experts in RAM when it's big.
fn add_llama_model(s: &mut Settings, path: PathBuf) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "model".into());
    // the first part of a split file: Model-00001-of-00002 -> Model
    let base = match stem.rfind("-00001-of-") {
        Some(i) => stem[..i].to_string(),
        None => stem,
    };
    let mut name = base.clone();
    let mut n = 2;
    while s.llama_models.iter().any(|m| m.name == name) {
        name = format!("{base}-{n}");
        n += 1;
    }
    let port = s.free_port(8081);
    let big = std::fs::metadata(&path).map(|m| m.len() > 9 << 30).unwrap_or(false);
    log(&format!("llama.cpp model added: {name} ({})", path.display()));
    s.llama_models.push(config::LlamaModel { name: name.clone(), gguf: path, port, cpu_moe: big, ..Default::default() });
    name
}

/// A picked .basalt file becomes a Basalt model. Err: why it can't.
fn add_basalt_model(s: &mut Settings, path: PathBuf) -> Result<String, String> {
    let facts = basalt::read(&path).map_err(|e| format!("That file can't be used: {e}"))?;
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "model".into());
    let base = stem.strip_suffix("-01").unwrap_or(&stem).to_string(); // the first part of a split one
    let name = std::iter::once(base.clone()).chain((2..).map(|i| format!("{base}-{i}")))
        .find(|n| !s.basalt_models.iter().any(|m| m.name.eq_ignore_ascii_case(n))).unwrap_or(base);
    let new = config::BasaltModel::default();
    let ctx = if facts.layout.max_ctx > 0 { new.ctx.min(facts.layout.max_ctx.min(u32::MAX as u64) as u32) } else { new.ctx };
    log(&format!("Basalt model added: {name} ({})", path.display()));
    s.basalt_models.push(config::BasaltModel { name: name.clone(), file: path, port: s.free_port(8110), ctx, ..new });
    Ok(name)
}

/// llama-server and Basalt are stopped after the idle time (Settings › General; 10 min if unset).
fn own_idle(a: &mut App, health: Server) {
    let m = &a.sample.metrics;
    let reqs = m.as_ref().map(|m| m.total_requests).unwrap_or(0);
    if health != Server::Ready || m.as_ref().map(|m| m.running > 0).unwrap_or(false) || reqs != a.llama_reqs {
        a.llama_active = Instant::now();
        a.llama_reqs = reqs;
        return;
    }
    let min = a.settings.idle_min_of(&a.paths.preset).unwrap_or(10) as u64;
    if min > 0 && a.op.is_none() && a.llama_active.elapsed() > Duration::from_secs(min * 60) {
        log(&format!("{} idle for {min} min: stopping", a.paths.engine().name()));
        a.llama_active = Instant::now();
        begin(a, Op::Unload);
    }
}

/// Basalt reads its settings when it starts: a running one has the old ones until then.
fn basalt_restart(a: &mut App) {
    if a.paths.engine() == Engine::Basalt && a.server != Server::Down {
        a.restart_hint = Some(a.paths.preset.clone());
    }
}

/// Send the thinking default to Strata (in the background; it keeps it between starts).
fn apply_thinking(a: &App) {
    if a.paths.own.is_some() {
        return; // Basalt gets it at each start; llama-server has no such default, and chats set it themselves
    }
    let port = a.port.load(Ordering::Relaxed);
    let effort = a.settings.thinking.clone();
    let cap = a.settings.thinking_cap;
    std::thread::spawn(move || match strata::set_thinking(port, effort.as_deref(), cap) {
        Ok(()) => log(&format!("thinking default: {} cap {cap}", effort.as_deref().unwrap_or("Strata's own"))),
        Err(e) => log(&format!("thinking default not set: {e}")),
    });
}

/// Settings › Panel's list: move, re-form, toggle the option of, hide or add an item, within the caps.
/// A Strata preset's context when none is set here.
fn preset_ctx(a: &App, id: &str) -> u32 {
    a.presets.iter().find(|p| p.name == id).and_then(|p| p.ctx).unwrap_or(0)
}

/// Saved setups ("model|name"): save how it's set now, set it that way, switch to it, delete.
fn setup_action(a: &mut App, what: &str, value: &str) {
    let Some((id, name)) = value.split_once('|') else { return };
    let ctx = preset_ctx(a, id);
    match what {
        "save" => {
            if !a.settings.save_setup(id, name, ctx) {
                toast(a, "Give it a name first");
                return;
            }
            log(&format!("setup saved: {id} / {}", name.trim()));
        }
        "delete" => a.settings.delete_setup(id, name),
        "set" | "switch" => {
            let was = a.settings.setup_name(id, ctx);
            if !a.settings.use_setup(id, name) {
                return;
            }
            let changed = was.as_deref() != Some(name);
            log(&format!("setup: {id} / {name}"));
            if a.paths.preset == id {
                a.paths.use_model(id, &a.settings);
                set_backend(&a.paths);
                if changed && a.server != Server::Down {
                    // picked from the panel's menu: run it that way now, unless it's in the middle of an answer
                    if what == "switch" && a.op.is_none() && !waited_on(a) {
                        a.settings.save(&a.paths.settings);
                        begin(a, Op::Restart);
                        return;
                    }
                    a.restart_hint = Some(id.to_string());
                    if what == "switch" {
                        toast(a, "It's answering: restart it to use this profile");
                    }
                }
            } else if what == "switch" {
                a.settings.save(&a.paths.settings);
                switch_model(a, id, None);
                return;
            }
        }
        _ => return,
    }
    a.settings.save(&a.paths.settings);
    refresh(a);
}

/// What Settings › Panel arranges, as one thing to go back to.
#[derive(Clone, PartialEq)]
struct PanelSetup {
    items: Vec<config::PanelItem>,
    buttons: Vec<String>,
    bar_style: String,
    small_style: String,
    bar_split: bool,
}

impl PanelSetup {
    fn of(s: &Settings) -> Self {
        Self { items: s.items.clone(), buttons: s.buttons.clone(), bar_style: s.bar_style.clone(), small_style: s.small_style.clone(), bar_split: s.bar_split }
    }
    fn put(self, s: &mut Settings) {
        (s.items, s.buttons, s.bar_style, s.small_style, s.bar_split) = (self.items, self.buttons, self.bar_style, self.small_style, self.bar_split);
    }
}

/// Something being dragged in Settings › Panel: the panel as it was, and as it would be if dropped now.
struct PanelDrag {
    key: String,
    start: arrange::Arrangement,
    now: arrange::Arrangement,
    zone: arrange::Zone,
}

/// Keep the panel's last setup for Undo, if this change touched it.
fn remember_panel(a: &mut App, before: PanelSetup) {
    if before != PanelSetup::of(&a.settings) {
        a.edit_undo.push(before);
        if a.edit_undo.len() > 50 {
            a.edit_undo.remove(0);
        }
    }
}

/// Every reading (whose module is on) and button the editor shows, in the shelf's order.
fn edit_keys(s: &Settings) -> Vec<String> {
    let readings = config::ITEMS.iter().filter(|k| s.shows(k.key)).map(|k| k.key.to_string());
    readings.chain(BUTTON_KEYS.iter().map(|(k, _)| format!("{}{k}", arrange::BTN))).collect()
}

/// What's being dragged, with the pointer now at (x, y) in the drawing.
fn drag_step(s: &Settings, drag: Option<&PanelDrag>, key: &str, x: f32, y: f32) -> PanelDrag {
    let (all, style) = (edit_keys(s), arrange::Style::of(s));
    let start = match drag {
        Some(d) if d.key == key => d.start.clone(),
        _ => arrange::Arrangement::of(s),
    };
    let (zone, at) = arrange::target(&start, key, x, y, &all, &style);
    let now = start.moved(key, zone, at, &style);
    PanelDrag { key: key.to_string(), start, now, zone }
}

fn edit_move(a: &mut App, key: &str, x: f32, y: f32) {
    let next = drag_step(&a.settings, a.drag.as_ref(), key, x, y);
    let same = a.drag.as_ref().is_some_and(|d| d.now == next.now && d.zone == next.zone);
    a.drag = Some(next);
    if !same {
        fill_editor(a);
    }
}

fn edit_drop(a: &mut App) {
    let Some(d) = a.drag.take() else { return };
    let before = PanelSetup::of(&a.settings);
    d.now.save_to(&mut a.settings);
    remember_panel(a, before);
    a.settings.save(&a.paths.settings);
    refresh(a);
}

/// Fill Settings › Panel's editor: where everything sits now, or would if what's dragged were dropped.
fn fill_editor(a: &App) {
    let sel = a.full.as_ref().map(|w| w.global::<Bridge>().get_item_sel().to_string()).unwrap_or_default();
    each_bridge(a, |b| editor_state(b, &a.edit_blocks, &a.settings, a.drag.as_ref(), &sel, !a.edit_undo.is_empty()));
}

fn editor_state(b: &Bridge, blocks: &Rc<VecModel<EditBlock>>, s: &Settings, drag: Option<&PanelDrag>, sel: &str, undo: bool) {
    let (all, style) = (edit_keys(s), arrange::Style::of(s));
    let now = drag.map(|d| d.now.clone()).unwrap_or_else(|| arrange::Arrangement::of(s));
    let l = arrange::layout(&now, &all, &style);
    let bars_full = now.bars.len() >= s.bar_cap();
    let nums_full = now.nums.len() >= config::MAX_NUMBERS;
    let rows: Vec<EditBlock> = all
        .iter()
        .filter_map(|key| {
            let p = l.placed.iter().find(|p| &p.key == key)?;
            let base = EditBlock {
                key: key.as_str().into(),
                x: p.rect.x,
                y: p.rect.y,
                w: p.rect.w,
                h: p.rect.h,
                shelf: p.zone == arrange::Zone::Shelf,
                ..Default::default()
            };
            if let Some(btn) = key.strip_prefix(arrange::BTN) {
                let label = BUTTON_KEYS.iter().find(|(k, _)| *k == btn).map(|(_, l)| *l).unwrap_or(btn);
                return Some(EditBlock { form: "button".into(), label: label.into(), room: now.btns.len() < 2, ..base });
            }
            let k = config::kind(key)?;
            let (bar, tile) = monitor::both_ways(s, key);
            let is_bar = p.zone == arrange::Zone::Bars;
            Some(EditBlock {
                form: if p.main { "main" } else if is_bar { "bar" } else { "number" }.into(),
                label: k.label.into(),
                bar,
                tile,
                can_bar: k.can_bar && (is_bar || !bars_full),
                can_num: !is_bar || !nums_full,
                room: !nums_full || (k.can_bar && !bars_full),
                // a bar has no trend, clock or °F: only its size
                option: if is_bar && k.sub != "Size" { "".into() } else { k.sub.into() },
                option_on: s.items.iter().find(|i| &i.key == key).map(|i| i.sub).unwrap_or(k.sub_default),
                ..base
            })
        })
        .collect();
    b.set_edit_sel(rows.iter().find(|r| r.key == sel && !r.shelf).cloned().unwrap_or_default());
    // what can stand in for the picked one while it has nothing to show
    let mut others = vec![Choice { key: "".into(), label: "Nothing".into() }];
    let item = s.items.iter().find(|i| i.key == sel);
    let other = item.and_then(|i| s.other_for(i)).map(|k| (k.key, k.label)).unwrap_or(("", "Nothing"));
    others.extend(item.map(|i| s.others_for(i)).unwrap_or_default().iter().map(|k| Choice { key: k.key.into(), label: k.label.into() }));
    if b.get_edit_others().iter().ne(others.iter().cloned()) {
        b.set_edit_others(ModelRc::new(VecModel::from(others)));
    }
    b.set_edit_other(other.0.into());
    b.set_edit_other_text(other.1.into());
    sync(blocks, rows);
    if b.get_edit_blocks().row_count() != blocks.row_count() || blocks.row_count() == 0 || !b.get_edit_ready() {
        b.set_edit_blocks(ModelRc::from(blocks.clone()));
        b.set_edit_ready(true);
    }
    let mut shown = s.clone();
    now.save_to(&mut shown);
    let (sample, speed) = monitor::example();
    b.set_edit_label_w(monitor::build(&shown, &sample, &speed, true, true).label_w);
    b.set_edit_h(l.height);
    b.set_edit_panel_h(l.panel_h);
    b.set_edit_card_h(l.card_h);
    b.set_edit_actions_y(l.actions_y);
    b.set_edit_shelf_btn_y(l.shelf_btn_y);
    b.set_edit_to_shelf(drag.is_some_and(|d| d.zone == arrange::Zone::Shelf));
    b.set_edit_undo(undo);
}

fn edit_items(s: &mut Settings, what: &str, key: &str) {
    let bars = s.items.iter().filter(|i| i.bar && s.shows(&i.key)).count();
    let nums = s.items.iter().filter(|i| !i.bar && s.shows(&i.key)).count();
    let cap = s.bar_cap();
    let pos = s.items.iter().position(|i| i.key == key);
    match (what, pos) {
        ("up" | "down", Some(i)) => {
            let group = s.items[i].bar;
            let other = if what == "up" {
                (0..i).rev().find(|&j| s.items[j].bar == group && s.shows(&s.items[j].key))
            } else {
                (i + 1..s.items.len()).find(|&j| s.items[j].bar == group && s.shows(&s.items[j].key))
            };
            if let Some(j) = other {
                s.items.swap(i, j);
            }
        }
        ("bar", Some(i)) if bars < cap && config::kind(key).map(|k| k.can_bar).unwrap_or(false) => {
            let mut it = s.items.remove(i);
            it.bar = true;
            s.items.push(it);
        }
        ("num", Some(i)) if nums < config::MAX_NUMBERS => {
            let mut it = s.items.remove(i);
            it.bar = false;
            s.items.push(it);
        }
        ("sub", Some(i)) => s.items[i].sub = !s.items[i].sub,
        ("remove", Some(i)) => {
            s.items.remove(i);
        }
        ("add", None) => {
            let Some(k) = config::kind(key) else { return };
            if !s.shows(key) {
                return;
            }
            let bar_room = k.can_bar && bars < cap;
            // sizes read best as bars; the rest as numbers unless those are full
            let bar = bar_room && (matches!(key, "vram" | "ram" | "context") || nums >= config::MAX_NUMBERS);
            if bar || nums < config::MAX_NUMBERS {
                s.items.push(config::PanelItem::new(key, bar));
            }
        }
        _ => {}
    }
    s.fit_caps();
}

/// The example preview (the Look tab's side panel) and the bar styles.
fn panel_settings(b: &Bridge, s: &Settings) {
    let (sample, speed) = monitor::example();
    let pv = monitor::build(s, &sample, &speed, true, true);
    b.set_pv_has_main(pv.main.is_some());
    if let Some(m) = pv.main.clone() {
        b.set_pv_main(m);
    }
    b.set_pv_bars(ModelRc::new(VecModel::from(pv.bars)));
    b.set_pv_tiles(ModelRc::new(VecModel::from(pv.tiles)));

    b.set_opt_bar_style(s.bar_style.clone().into());
    b.set_opt_small_style(s.small_style.clone().into());
    b.set_opt_bar_split(s.bar_split);
    b.set_pv_label_w(pv.label_w);
}

/// What the mini widget can show.
/// What the panel's two bottom buttons can be (Settings › Panel).
const BUTTON_KEYS: [(&str, &str); 6] = [("web", "Web UI"), ("restart", "Restart"), ("chat", "Chat"), ("opencode", "OpenCode"), ("copy", "Copy API"), ("logs", "Logs")];

const MINI_KEYS: [(&str, &str); 12] = [
    ("status", "Status"),
    ("vram", "VRAM"),
    ("ram", "RAM"),
    ("context", "Context"),
    ("speed", "Speed"),
    ("perf", "Performance"),
    ("temp", "GPU temp"),
    ("hotspot", "Hotspot"),
    ("cpu", "CPU load"),
    ("cputemp", "CPU temp"),
    ("last", "Last"),
    ("shared", "Shared"),
];

/// Pick another Strata preset: a running server switches to it; a stopped one starts it next time.
/// `ctx`: with the context an app asked for (model, context, app).
fn switch_model(a: &mut App, name: &str, ctx: Option<(String, u32, String)>) {
    if name == a.paths.preset {
        return;
    }
    if a.op.is_some() {
        toast(a, "Wait for the current step to finish");
        return;
    }
    a.app_ctx = ctx;
    let old = (a.paths.preset.clone(), a.paths.port);
    a.paths.use_model(name, &a.settings);
    set_backend(&a.paths);
    a.llama_active = Instant::now();
    a.text_used = None;
    a.port.store(a.paths.port, Ordering::Relaxed);
    a.settings.preset = (name != PRESET).then(|| name.to_string());
    sync_sharing(a);
    a.settings.save(&a.paths.settings);
    a.speed = Speed::new();
    log(&format!("model: {} -> {name}", old.0));
    if a.server != Server::Down {
        a.switch_from = Some(old);
        begin(a, Op::Switch);
    } else {
        if !std::mem::take(&mut a.quiet) {
            toast(a, &format!("Start runs {}", a.settings.model_label(name)));
        }
        refresh(a);
        kick(a);
    }
}

/// The model to use when none is chosen: the first in the list (other than `not`).
fn first_model(a: &App, not: Option<&str>) -> Option<String> {
    let llama = a.settings.llama_shown().map(|m| format!("{LLAMA_PREFIX}{}", m.name));
    let basalt = a.settings.basalt_shown().map(|m| format!("{BASALT_PREFIX}{}", m.name));
    a.presets.iter().map(|p| p.name.clone()).chain(llama).chain(basalt).find(|n| Some(n.as_str()) != not)
}

fn pick_first_model(a: &mut App) {
    if !a.paths.preset.is_empty() || a.op.is_some() {
        return;
    }
    if let Some(m) = first_model(a, None) {
        a.paths.use_model(&m, &a.settings);
        set_backend(&a.paths);
        a.port.store(a.paths.port, Ordering::Relaxed);
        log(&format!("model: {m} (the first one found)"));
        a.settings.preset = Some(m);
        a.settings.save(&a.paths.settings);
    }
}

/// The first-run page's state.
struct Welcome {
    /// ticked, by key
    want: Vec<String>,
    /// looked for, with what turned up
    found: std::collections::BTreeMap<String, setup::Found>,
    looking: bool,
    /// Done was clicked before looking: look, then finish
    finish: bool,
}

impl Welcome {
    fn new(s: &Settings) -> Self {
        // first time: everything ticked, and still nothing looked for until the button; later: what's allowed now
        let want = setup::PLACES.iter().map(|p| p.0).filter(|k| !s.setup_done || s.may_look(k)).map(String::from).collect();
        Welcome { want, found: Default::default(), looking: false, finish: false }
    }
}

fn welcome_rows(a: &App) -> Vec<PlaceRow> {
    let w = &a.welcome;
    setup::PLACES
        .iter()
        .map(|(key, label, what, place)| {
            let want = w.want.iter().any(|k| k == key);
            let hit = w.found.get(*key);
            PlaceRow {
                key: (*key).into(),
                label: (*label).into(),
                what: (*what).into(),
                place: (*place).into(),
                want,
                state: match hit { Some(Some(_)) => 1, Some(None) => 2, None => 0 },
                result: match hit { Some(Some((_, t))) => t.as_str().into(), Some(None) => "not found".into(), None => "".into() },
            }
        })
        .collect()
}

fn welcome_action(a: &mut App, what: &str, key: &str) {
    match what {
        "want" => {
            if let Some(i) = a.welcome.want.iter().position(|k| k == key) {
                a.welcome.want.remove(i);
                a.welcome.found.remove(key);
            } else {
                a.welcome.want.push(key.to_string());
            }
        }
        "look" if !a.welcome.looking => {
            a.welcome.looking = true;
            a.welcome.found.clear();
            let (want, dir) = (a.welcome.want.clone(), a.settings.llama_dir.clone());
            log(&format!("setup: looking for {}", want.join(", ")));
            std::thread::spawn(move || {
                for key in want {
                    let hit = setup::look(&key, &dir);
                    later(move |a| {
                        if a.welcome.want.contains(&key) {
                            a.welcome.found.insert(key, hit);
                        }
                        refresh(a);
                    });
                }
                later(|a| {
                    a.welcome.looking = false;
                    if std::mem::take(&mut a.welcome.finish) {
                        welcome_action(a, "done", "");
                    }
                    refresh(a);
                });
            });
        }
        "folder" => {
            a.settings.set_ext("llama", true);
            a.settings.set_ext("folders", true);
            action(a, "folder-add");
        }
        // ticked but not looked for yet: look first, so what's there is really set up
        "done" if a.welcome.want.iter().any(|k| !a.welcome.found.contains_key(k)) => {
            a.welcome.finish = true;
            return welcome_action(a, "look", "");
        }
        "done" | "skip" => {
            let use_it = |a: &App, k: &str| what == "done" && a.welcome.want.iter().any(|w| w == k);
            let hit = |a: &App, k: &str| a.welcome.found.get(k).cloned().flatten().filter(|_| use_it(a, k)).map(|h| h.0);
            if what == "done" || !a.settings.setup_done {
                let allowed: Vec<String> = setup::PLACES.iter().map(|p| p.0).filter(|k| use_it(a, k)).map(String::from).collect();
                log(&format!("setup: {what}, may look for: {}", if allowed.is_empty() { "nothing".into() } else { allowed.join(", ") }));
                a.settings.look_for = Some(allowed);
            }
            a.settings.setup_done = true;
            if let Some(d) = hit(a, setup::LLAMA) {
                a.settings.llama_dir = d;
                a.settings.set_ext("llama", true);
            }
            if let Some(d) = hit(a, setup::JAN) {
                a.settings.set_ext("llama", true);
                a.settings.set_ext("folders", true);
                if !a.settings.model_folders.contains(&d) {
                    a.settings.model_folders.push(d.clone());
                }
                folders::scan_folder(&mut a.settings, &d);
                a.jan_dir = Some(d);
            }
            if !a.settings.may_look(setup::JAN) {
                a.jan_dir = None;
            }
            a.paths.look(&a.settings);
            if a.settings.may_look(setup::STRATA) { load_presets(a, true) } else { a.presets.clear() }
            pick_first_model(a);
            a.settings.save(&a.paths.settings);
            // nothing on this PC yet: on to getting one
            if hit(a, setup::STRATA).is_none() && a.settings.llama_shown().next().is_none() {
                get_ui::open(a);
            } else {
                each_bridge(a, |b| b.set_tab("models".into()));
            }
        }
        _ => return,
    }
    refresh(a);
}

/// Ask Strata for its presets in the background (at most once a minute unless forced).
fn load_presets(a: &mut App, force: bool) {
    if !a.settings.may_look(setup::STRATA) {
        return;
    }
    if !force && a.presets_at.map(|t| t.elapsed() < Duration::from_secs(60)).unwrap_or(false) {
        return;
    }
    a.presets_at = Some(Instant::now());
    let strata_cmd = a.paths.strata.clone();
    std::thread::spawn(move || {
        let list = config::list_presets(&strata_cmd);
        later(move |a| {
            if !list.is_empty() {
                // a context picked here that the preset now has: Strata keeps it, nothing left to pass
                let before = a.settings.model_ctx.len();
                let touched = &a.ctx_touched;
                a.settings.model_ctx.retain(|id, c| touched.contains(id) || !list.iter().any(|p| &p.name == id && p.ctx == Some(*c)));
                if a.settings.model_ctx.len() != before {
                    a.settings.save(&a.paths.settings);
                }
                a.presets = list;
                pick_first_model(a);
                refresh(a);
            }
        });
    });
}

fn ipc(a: &mut App, code: usize) {
    if let Some(cmd) = COMMANDS.get(code).filter(|c| !c.is_empty()) {
        log(&format!("command from another copy: {cmd}"));
        if a.polled { action(a, cmd) } else { a.pending = Some(cmd.to_string()) }
    }
}

// ---- panel ------------------------------------------------------------------------------------------

fn hwnd_of<W: ComponentHandle>(ui: &W) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match ui.window().window_handle().window_handle().map(|h| h.as_raw()) {
        #[cfg(windows)]
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        #[cfg(unix)]
        Ok(RawWindowHandle::Xlib(h)) => h.window as isize,
        #[cfg(unix)]
        Ok(RawWindowHandle::Xcb(h)) => h.window.get() as isize,
        _ => 0,
    }
}

/// A click on the tray icon. While the panel is open, pressing the icon takes the keyboard from it, which already closed
/// or shrank it (`clicked_away`): then the click is done, and mustn't open it again.
fn toggle_panel(a: &mut App, anchor: Option<(i32, i32)>) {
    const SAME: Duration = Duration::from_millis(400);
    let done = a.away_held.load(Ordering::Relaxed) || a.away_at.elapsed() < SAME;
    match (a.visible, a.mini) {
        (true, false) if shrinks(a) => shrink(a),
        (true, false) => hide_panel(a),
        _ if done => {}
        (true, true) => expand(a),
        (false, _) if a.hidden_at.elapsed() > SAME => show_panel(a, anchor),
        _ => {}
    }
}

fn show_panel(a: &mut App, anchor: Option<(i32, i32)>) {
    a.anchor = anchor.unwrap_or_else(win::tray_corner);
    a.mini = false;
    a.mini_at = None;
    a.mini_from = None;
    load_presets(a, false);
    let b = a.ui.global::<Bridge>();
    b.set_view("main".into());
    b.set_qpage("".into());
    b.set_model_sel("".into());
    b.set_menu_open(false);
    b.set_models_open(false);
    b.set_toast("".into());
    b.set_appear(false);
    a.ui.global::<TipState>().set_shown(false);
    a.visible = true;
    refresh(a);
    kick(a);
    if a.styled == 0 {
        a.ui.window().set_position(slint::PhysicalPosition::new(-32000, -32000));
    }
    win::before_show(hwnd_of(&a.ui) as _);
    let _ = a.ui.window().show();
    let hwnd = hwnd_of(&a.ui);
    if hwnd != 0 && a.styled != hwnd {
        win::style_flyout(hwnd as _);
        a.styled = hwnd;
    }
    place(a);
    if hwnd != 0 {
        win::to_front(hwnd);
    }
    stack_panel(a);
    #[cfg(unix)]
    if hwnd == 0 {
        // the window is only made after this returns: then it gets its place, and all the rest of the above
        let weak = a.ui.as_weak();
        let _ = slint::spawn_local(async move {
            let Some(ui) = weak.upgrade() else { return };
            if ui.window().winit_window().await.is_ok() {
                later(|a| {
                    let hwnd = hwnd_of(&a.ui);
                    if a.visible && hwnd != 0 {
                        win::style_flyout(hwnd);
                        a.styled = hwnd;
                        place(a);
                        win::to_front(hwnd);
                        stack_panel(a);
                    }
                });
            }
        });
    }
    let weak = a.ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(16), move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<Bridge>().set_appear(true);
        }
    });
}

fn place(a: &mut App) {
    #[cfg(unix)]
    DRAGGED.set(false);
    let w = a.ui.window();
    let size = w.size();
    let (pw, ph) = (size.width as i32, size.height as i32);
    if a.mini {
        if let Some((x, y)) = a.mini_at {
            let wa = win::work_area_at(x + pw / 2, y + ph / 2);
            let p = (x.clamp(wa.left, (wa.right - pw).max(wa.left)), y.clamp(wa.top, (wa.bottom - ph).max(wa.top)));
            a.placed = Some(p);
            w.set_position(slint::PhysicalPosition::new(p.0, p.1));
        }
        return;
    }
    // from the widget: the logo stays where it is
    if let (Some(at), true) = (a.mini_at.take(), a.settings.movable) {
        a.mini_from = Some(at);
        a.settings.panel_pos = Some(at);
        a.settings.save(&a.paths.settings);
    }
    // (what's open beside the panel comes on top of the panel's own width)
    let panel = (PANEL_W * w.scale_factor()).round() as i32;
    let side = if a.ui.get_side_open() { (pw - panel).max(0) } else { 0 };
    let own = pw - side;
    let (x, y) = match a.settings.panel_pos.filter(|_| a.settings.movable) {
        Some((x, y)) => {
            // kept on screen if the monitor setup changed or the panel grew
            let wa = win::work_area_at(x + own / 2, y + 20);
            (x.clamp(wa.left, (wa.right - own).max(wa.left)), y.clamp(wa.top, (wa.bottom - ph).max(wa.top)))
        }
        None => win::flyout_position(a.anchor.0, a.anchor.1, own, ph, w.scale_factor()),
    };
    let wa = win::work_area_at(x + own / 2, y + 20);
    let (x, shift) = with_side(x, own, (side, side > 0 && a.ui.global::<Bridge>().get_quick_left()), (wa.left, wa.right));
    a.side_shift = shift;
    a.placed = Some((x, y));
    w.set_position(slint::PhysicalPosition::new(x, y));
}

fn hide_panel(a: &mut App) {
    if !a.visible {
        return;
    }
    a.visible = false;
    a.mini = false;
    a.mini_at = None;
    a.mini_from = None;
    a.hidden_at = Instant::now();
    hide_list(a);
    a.ui.global::<Bridge>().set_menu_open(false);
    a.ui.global::<TipState>().set_shown(false);
    let _ = a.ui.window().hide();
    refresh(a);
}

/// Shrink the panel to the mini widget: from the logo, the minimize button or a click elsewhere, always the same way.
/// The logo stays put. If the panel had to move to fit on the screen when it opened from the widget, the widget goes back
/// to where it was.
fn shrink(a: &mut App) {
    if !a.visible || a.mini {
        return;
    }
    hide_list(a);
    let pos = a.ui.window().position();
    a.mini_at = Some(a.mini_from.take().unwrap_or((pos.x + a.side_shift, pos.y)));
    a.mini = true;
    let b = a.ui.global::<Bridge>();
    b.set_menu_open(false);
    b.set_models_open(false);
    b.set_model_sel("".into());
    b.set_qpage("".into());
    a.ui.global::<TipState>().set_shown(false);
    refresh(a); // the window shrinks; Resized places it
}

fn expand(a: &mut App) {
    if !a.mini {
        return;
    }
    a.mini = false;
    if !a.settings.movable {
        a.mini_from = a.mini_at.take(); // the panel opens by the tray icon; the widget keeps its place
    }
    a.ui.global::<Bridge>().set_view("main".into());
    refresh(a);
    to_front(hwnd_of(&a.ui));
}

fn to_front(hwnd: isize) {
    win::to_front(hwnd);
}

// ---- a folder's models, beside the model menu ----

thread_local! {
    /// The user dragged the panel or the widget since it was last put somewhere.
    #[cfg(unix)]
    static DRAGGED: Cell<bool> = const { Cell::new(false) };
    /// The window made next must not take the keyboard.
    static QUIET: Cell<bool> = const { Cell::new(false) };
    /// The window made next gets a taskbar button. Asking for one right after it's shown is too early for Windows.
    static ON_TASKBAR: Cell<bool> = const { Cell::new(false) };
}

fn list_in_front(a: &App) -> bool {
    a.list_on && list_took_over(a)
}

/// The list has the keyboard, though it was only just opened.
fn list_took_over(a: &App) -> bool {
    let h = a.list.as_ref().map(|w| hwnd_of(w)).unwrap_or(0);
    h != 0 && win::front() == h
}

fn wire_list(w: &ListWindow) {
    let b = w.global::<Bridge>();
    wire_bridge(&b, false);
    b.on_choose(|kind, value| {
        let (kind, value) = (kind.to_string(), value.to_string());
        later(move |a| {
            if kind == "model" {
                a.ui.global::<Bridge>().set_models_open(false); // picked: the menu's work is done
                hide_list(a);
            }
            choose(a, &kind, &value);
        });
    });
    b.on_close(|| later(|a| a.ui.global::<Bridge>().set_models_open(false)));
    b.on_list_hover(|on| later(move |a| {
        let b = a.ui.global::<Bridge>();
        b.set_fly_hover(on);
        if on {
            b.set_models_entered(true);
        }
    }));
    // its right-click menu opens in the panel, level with the row
    b.on_list_context(|| later(|a| {
        let Some(w) = a.list.as_ref().filter(|_| a.list_on) else { return };
        let (l, b) = (w.global::<Bridge>(), a.ui.global::<Bridge>());
        b.set_renaming("".into());
        b.set_ctx_id(l.get_ctx_id());
        b.set_ctx_group(l.get_ctx_group());
        b.set_ctx_pinned(l.get_ctx_pinned());
        b.set_ctx_setups(l.get_ctx_setups());
        b.set_ctx_sub(l.get_ctx_sub());
        b.set_ctx_x(if b.get_side_left() { MENU_X.0 + 4.0 } else { MENU_X.1 - 234.0 });
        b.set_ctx_y(b.get_list_top() + l.get_ctx_y());
        b.set_ctx_kind("model".into());
        l.set_ctx_kind("".into());
        to_front(hwnd_of(&a.ui));
    }));
    b.on_list_rename(|_| later(|a| {
        a.ui.global::<Bridge>().set_renaming("".into());
        to_front(hwnd_of(&a.ui));
    }));
    w.window().on_winit_window_event(|_, ev| {
        if let winit::event::WindowEvent::Resized(_) = ev {
            // now it knows how tall it is
            later(|a| if a.list_on { place_list(a) });
        }
        if let winit::event::WindowEvent::Focused(false) = ev {
            later(|a| {
                let front = win::front();
                if a.list_on && front != hwnd_of(&a.ui) {
                    clicked_away(a);
                }
            });
        }
        EventResult::Propagate
    });
}

/// Show `folder`'s models beside the menu, level with its row (`y`, in the panel); "": none.
fn show_list(a: &mut App, folder: &str, y: f32) {
    if folder.is_empty() || !a.visible || a.mini {
        hide_list(a);
        return;
    }
    if a.list.is_none() {
        QUIET.set(true);
        let w = ListWindow::new();
        QUIET.set(false);
        let w = match w {
            Ok(w) => w,
            Err(e) => return log(&format!("a folder's list: the window couldn't be made: {e}")),
        };
        wire_list(&w);
        a.list = Some(w);
    }
    a.list_y = y;
    let left = side_left(a);
    let Some(w) = a.list.as_ref() else { return };
    let (from, to) = (a.ui.global::<Bridge>(), w.global::<Bridge>());
    from.set_side_left(left);
    w.global::<Theme>().set_dark(a.ui.global::<Theme>().get_dark());
    mirror(&from, &to);
    to.set_models_folder(folder.into());
    to.set_arranging(from.get_arranging());
    to.set_models_settled(true);
    if to.get_renaming() != from.get_renaming() {
        to.set_renaming("".into());
    }
    place_list(a);
    let Some(w) = a.list.as_ref() else { return };
    if hwnd_of(w) == 0 {
        QUIET.set(true);
        let shown = w.show();
        QUIET.set(false);
        if let Err(e) = shown {
            log(&format!("a folder's list: the window couldn't be shown: {e}"));
        }
        win::style_flyout(hwnd_of(w) as _);
        place_list(a);
        if list_took_over(a) {
            to_front(hwnd_of(&a.ui));
        }
    }
    let h = a.list.as_ref().map(|w| hwnd_of(w)).unwrap_or(0);
    if h != 0 {
        win::show_quietly(h);
        win::stack_panel(h as _, None);
    }
    a.list_on = true;
    #[cfg(unix)]
    if let Some(w) = a.list.as_ref().filter(|_| h == 0) {
        // (made only after this returns, like the panel's)
        let weak = w.as_weak();
        let _ = slint::spawn_local(async move {
            let Some(w) = weak.upgrade() else { return };
            if w.window().winit_window().await.is_ok() {
                later(|a| {
                    let h = a.list.as_ref().map(|w| hwnd_of(w)).unwrap_or(0);
                    if a.list_on && h != 0 {
                        win::style_flyout(h);
                        place_list(a);
                        win::stack_panel(h, None);
                        if list_took_over(a) {
                            to_front(hwnd_of(&a.ui));
                        }
                    }
                });
            }
        });
    }
}

fn place_list(a: &mut App) {
    let Some(w) = a.list.as_ref() else { return };
    let b = a.ui.global::<Bridge>();
    let scale = a.ui.window().scale_factor();
    let px = |v: f32| (v * scale).round() as i32;
    let at = a.ui.window().position();
    let (lw, lh) = (px(LIST_W), px(w.get_want_h()));
    let x = if b.get_side_left() { at.x + px(MENU_X.0 + 3.0) - lw } else { at.x + px(MENU_X.1 - 3.0) };
    let wa = win::work_area_at(at.x + px(170.0), at.y + 20);
    // the list's first model level with the folder
    let y = (at.y + px(a.list_y - 32.0)).clamp(wa.top, (wa.bottom - lh).max(wa.top));
    b.set_list_top((y - at.y) as f32 / scale);
    b.set_list_bottom((y - at.y + lh) as f32 / scale);
    w.window().set_position(slint::PhysicalPosition::new(x, y));
}

fn hide_list(a: &mut App) {
    let front = list_in_front(a);
    if !std::mem::take(&mut a.list_on) {
        return;
    }
    if let Some(w) = a.list.as_ref() {
        win::hide(hwnd_of(w));
        w.global::<TipState>().set_shown(false);
        w.global::<Bridge>().set_renaming("".into());
    }
    a.ui.global::<Bridge>().set_fly_hover(false);
    if front && a.visible {
        to_front(hwnd_of(&a.ui));
    }
}

/// The panel's windows, tried without a mouse: a folder's list, and shrinking and growing. The log says how it went.
#[cfg(all(feature = "self-test", windows))]
fn self_test(a: &mut App) {
    fn at(h: isize) -> (i32, i32, i32, i32) {
        let mut r = unsafe { std::mem::zeroed() };
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect(h as _, &mut r) };
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }
    fn step(n: usize, before: Vec<(i32, i32, i32, i32)>) {
        slint::Timer::single_shot(Duration::from_millis(700), move || app(move |a| {
            use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindowVisible};
            let mut seen = before;
            let panel = at(hwnd_of(&a.ui));
            let say = |what: &str, ok: bool, more: String| log(&format!("self-test: {} {what} {more}", if ok { "ok  " } else { "FAIL" }));
            let shown = |a: &App| a.list.as_ref().is_some_and(|w| unsafe { IsWindowVisible(hwnd_of(w) as _) } != 0);
            let b = a.ui.global::<Bridge>();
            match n {
                0 => {
                    seen.push(panel);
                    b.set_models_folder("".into());
                    b.set_models_settled(true);
                    b.set_models_open(true);
                }
                1 => {
                    say("menu open: no list", !shown(a), String::new());
                    let g = b.get_model_groups();
                    b.set_folder_y(250.0);
                    b.set_over_folder(g.row_data(0).map(|g| g.name).unwrap_or_default());
                    b.set_models_folder(g.row_data(0).map(|g| g.name).unwrap_or_default());
                }
                2 | 3 => {
                    let l = a.list.as_ref().map(|w| at(hwnd_of(w))).unwrap_or_default();
                    let s = a.ui.window().scale_factor();
                    let edge = if b.get_side_left() { l.0 + l.2 - panel.0 - (MENU_X.0 * s) as i32 } else { l.0 - panel.0 - (MENU_X.1 * s) as i32 };
                    let rows = a.list.as_ref().map(|w| w.get_want_h()).unwrap_or(0.0);
                    say("folder: its list, touching the menu", shown(a) && edge.abs() < 8 && (l.3 as f32 / s - rows).abs() < 2.0, format!("{l:?} {} (menu open: {}, made: {}, window: {}, on: {}, mini: {}, folders: {})", b.get_models_folder(), b.get_models_open(), a.list.is_some(), a.list.as_ref().map(hwnd_of).unwrap_or(0), a.list_on, a.mini, b.get_model_groups().row_count()));
                    say("the panel didn't move, and keeps the keyboard", panel == seen[0] && !list_in_front(a) && unsafe { GetForegroundWindow() } as isize != a.list.as_ref().map(|w| hwnd_of(w)).unwrap_or(0), String::new());
                    let g = b.get_model_groups();
                    b.set_models_folder(if n == 2 && g.row_count() > 1 { g.row_data(1).map(|g| g.name).unwrap_or_default() } else { "".into() });
                }
                4 => {
                    say("off the folder: no list", !shown(a), String::new());
                    b.set_models_open(false);
                    shrink(a);
                }
                5 | 7 => {
                    say("shrunk: the logo stays put", a.mini && (panel.0, panel.1) == (seen[0].0, seen[0].1), format!("{panel:?}"));
                    expand(a);
                }
                6 | 8 => {
                    say("grown: where it was", !a.mini && panel == seen[0], format!("{panel:?}"));
                    if n == 8 {
                        // from a corner of the screen the panel has to move to fit; the widget goes back to its corner
                        a.mini_from = Some((seen[0].0 + 250, seen[0].1 + 350));
                    }
                    shrink(a);
                }
                9 => {
                    say("back to its own place", a.mini && panel.0 > seen[0].0 && panel.1 > seen[0].1, format!("{panel:?}"));
                    a.mini_at = Some((seen[0].0, seen[0].1));
                    expand(a);
                }
                10 => {
                    say("and the panel to its own", panel == seen[0], format!("{panel:?}"));
                    if !shrinks(a) {
                        return;
                    }
                    // a click on the tray icon: the panel loses the keyboard, then the icon says it was clicked
                    clicked_away(a);
                    toggle_panel(a, None);
                }
                11 => {
                    say("a click on the tray icon shrinks it, and it stays so", a.mini, format!("{panel:?}"));
                    clicked_away(a);
                    toggle_panel(a, None);
                }
                12 => {
                    say("the next click opens it", !a.mini && panel == seen[0], format!("{panel:?}"));
                    // the button held for longer than usual
                    clicked_away(a);
                    a.away_at = Instant::now() - Duration::from_secs(2);
                    a.away_held.store(true, Ordering::Relaxed);
                    toggle_panel(a, None);
                    a.away_held.store(false, Ordering::Relaxed);
                }
                13 => {
                    say("a slow click shrinks it too", a.mini, format!("{panel:?}"));
                    toggle_panel(a, None);
                }
                14 => {
                    say("and opens it again", !a.mini && panel == seen[0], format!("{panel:?}"));
                    toggle_panel(a, None);
                }
                15 => {
                    say("a click without a change of keyboard shrinks it", a.visible && a.mini, format!("{panel:?}"));
                    let dir = win::first_dir(&[&a.settings.pick_dir]);
                    log(&format!("self-test: a file dialog, in {}", dir.display()));
                    pick(a, move |parent| win::pick_file(parent, win::START_FILES, &dir), |_, _| {});
                }
                16 => {
                    // (that this runs at all says that the window isn't waiting for the dialog)
                    let d = win::dialog(win::START_FILES.0);
                    say("a file dialog is open, and the tray still answers", d.is_some() && a.picking, d.map(|d| win::texts_in(d)).unwrap_or_default());
                    toggle_panel(a, None);
                }
                17 => {
                    say("the tray icon opens the panel meanwhile", !a.mini && panel == seen[0], format!("{panel:?}"));
                    if let Some(d) = win::dialog(win::START_FILES.0) {
                        win::close(d);
                    }
                }
                _ => {
                    say("the dialog is closed, and the panel on top", !a.picking && win::dialog(win::START_FILES.0).is_none() && win::on_top(hwnd_of(&a.ui) as _), String::new());
                    return;
                }
            }
            step(n + 1, seen);
        }));
    }
    if a.mini {
        expand(a);
    } else if !a.visible {
        show_panel(a, None);
    }
    step(0, vec![]);
}

/// After opening something else: close the panel unless it's pinned open.
fn hide_if_transient(a: &mut App) {
    if a.settings.close_on_blur && !a.mini {
        hide_panel(a);
    }
}

// ---- design check: render every state to PNGs without opening a window (cargo run --features snapshot -- --snapshot dir)

#[cfg(feature = "snapshot")]
mod snapshot {
    use super::*;
    const PRESET: &str = "qwen4-35b"; // the example model in use
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{Platform, WindowAdapter};
    use std::cell::Cell;

    struct Headless {
        window: Rc<MinimalSoftwareWindow>,
        now: Rc<Cell<Duration>>,
    }
    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.window.clone())
        }
        fn duration_since_start(&self) -> Duration {
            self.now.get()
        }
    }

    /// The model menu's pointer rules, driven with a simulated pointer on the "models" shot (menu at x 84..334,
    /// y 60; folder rows Strata 92..134 and Jan 134..176; the list beside it from x 340). Prints one line per check.
    fn hover_test(ui: &PanelWindow, window: &Rc<MinimalSoftwareWindow>, now: &Rc<Cell<Duration>>) {
        use slint::platform::WindowEvent;
        let b = ui.global::<Bridge>();
        let at = |x: f32, y: f32| window.dispatch_event(WindowEvent::PointerMoved { position: slint::LogicalPosition::new(x, y) });
        let tick = |ms: u64| {
            for _ in 0..(ms / 20).max(1) {
                now.set(now.get() + Duration::from_millis(20));
                slint::platform::update_timers_and_animations();
            }
        };
        let check = |what: &str, ok: bool| println!("hover-test: {} {what}", if ok { "ok  " } else { "FAIL" });
        let open = || {
            b.set_models_open(true);
            b.set_models_folder("".into());
            b.set_over_folder("".into());
            b.set_models_entered(false);
            b.set_models_settled(true);
            b.set_menu_hover(false);
            b.set_fly_hover(false);
            // the list beside the menu, as the app would place it
            b.set_list_top(80.0);
            b.set_list_bottom(260.0);
        };
        open();
        tick(60);
        at(150.0, 74.0);
        tick(120);
        check("on the menu's title: no list", b.get_menu_hover() && b.get_models_folder() == "");
        at(150.0, 110.0);
        tick(100);
        check("on Strata: its list", b.get_models_folder() == "Strata");
        at(150.0, 150.0);
        tick(40);
        at(150.0, 155.0);
        tick(120);
        check("resting on Jan opens Jan", b.get_models_folder() == "Jan" && b.get_folder_y() > 130.0);
        // from Jan, heading up-right for the list across the Strata row: Strata must not open
        at(200.0, 145.0);
        tick(40);
        at(250.0, 125.0);
        tick(40);
        at(290.0, 112.0);
        tick(40);
        check("crossing Strata on the way to the list keeps Jan", b.get_models_folder() == "Jan");
        // onto the list, which is another window: the pointer leaves this one
        window.dispatch_event(WindowEvent::PointerExited);
        b.set_fly_hover(true);
        tick(600);
        check("on the list: the menu stays, with Jan", b.get_models_open() && b.get_models_folder() == "Jan");
        b.set_fly_hover(false);
        tick(400);
        check("leaving both closes it", !b.get_models_open());
        // back up from a folder to the title: its list goes, the menu stays
        open();
        tick(60);
        at(150.0, 110.0);
        tick(100);
        at(150.0, 90.0);
        tick(40);
        at(150.0, 74.0);
        tick(120);
        check("off the folder: no list, and the menu is still there", b.get_models_folder() == "" && b.get_models_open());
        at(150.0, 330.0);
        tick(400);
        check("moving onto the panel below closes it", !b.get_models_open());
        // a click on the model's name opens the menu, and it waits for the pointer
        at(110.0, 44.0);
        let button = slint::platform::PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerPressed { position: slint::LogicalPosition::new(110.0, 44.0), button });
        window.dispatch_event(WindowEvent::PointerReleased { position: slint::LogicalPosition::new(110.0, 44.0), button });
        tick(800);
        check("opened by a click: it stays, with no list", b.get_models_open() && b.get_models_folder() == "");
        b.set_models_open(false);
        window.dispatch_event(WindowEvent::PointerExited);
        tick(100);
    }

    // where the 16K choice turned up (found by the control run)
    thread_local! { static Y16: Cell<f32> = const { Cell::new(0.0) }; }

    /// The Models tab's context dropdown, clicked with a simulated pointer while the panel refreshes its model rows
    /// in the middle of the click (as the tray does every couple of seconds): once with a new list of choices (what
    /// it did), once keeping the list (`keep_lists`). The first Qwen4 row's dropdown is at about (263, 353) logical.
    fn click_test(ui: &PanelWindow, window: &Rc<MinimalSoftwareWindow>, now: &Rc<Cell<Duration>>) {
        use slint::platform::{PointerEventButton, WindowEvent};
        let b = ui.global::<Bridge>();
        let picked: Rc<std::cell::RefCell<Vec<String>>> = Rc::default();
        let p2 = picked.clone();
        b.on_choose(move |k, v| p2.borrow_mut().push(format!("{k} {v}")));
        let tick = |ms: u64| {
            for _ in 0..(ms / 20).max(1) {
                now.set(now.get() + Duration::from_millis(20));
                slint::platform::update_timers_and_animations();
            }
        };
        let pos = |x: f32, y: f32| slint::LogicalPosition::new(x, y);
        // the first model's row on the page with every model's context
        const CTX_Y: f32 = 111.0;
        const CTX_X: f32 = 340.0 + 234.0 - 20.0;
        // the side's back and close buttons
        const SIDE_BACK: f32 = 340.0 + 28.0;
        const SIDE_CLOSE: f32 = 340.0 + 320.0 - 30.0;
        // on the tab: Change…, and the row to its other settings
        const SWITCH_Y: f32 = 146.0;
        const OWN_Y: f32 = 230.0;
        let click = |x: f32, y: f32| {
            window.dispatch_event(WindowEvent::PointerMoved { position: pos(x, y) });
            window.dispatch_event(WindowEvent::PointerPressed { position: pos(x, y), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position: pos(x, y), button: PointerEventButton::Left });
            tick(300);
        };
        let say = |ok: bool, what: &str| println!("click-test: {} {what}", if ok { "ok    " } else { "FAIL  " });
        // another model: Change…, then the second one of the list; it's picked, and the tab is back
        click(285.0, SWITCH_Y);
        let open = b.get_qpage() == "switch" && ui.get_side_open();
        click(340.0 + 120.0, 54.0 + 4.0 + 42.0 * 1.5);
        say(open && !ui.get_side_open() && *picked.borrow() == ["model qwen4-35b-q4"], &format!("the model in use can be changed beside the panel: {}", picked.borrow().join(", ")));
        // the model's other settings open there too; the same row closes them, and so does the ×
        click(120.0, OWN_Y);
        let own = b.get_qpage() == "model" && picked.borrow().last().is_some_and(|p| p == &format!("quick-sel {PRESET}"));
        click(120.0, OWN_Y);
        let shut = !ui.get_side_open();
        click(120.0, OWN_Y);
        let again = ui.get_side_open();
        click(SIDE_CLOSE, 30.0);
        say(own && shut && again && !ui.get_side_open() && b.get_view() == "settings", "a model's settings open and close beside the panel");
        let click_with_refresh = |keep: bool| -> bool {
            picked.borrow_mut().clear();
            let rows = b.get_models();
            let models = rows.as_any().downcast_ref::<VecModel<ModelInfo>>().expect("a VecModel");
            // exactly as the control: open, then press and release on 16K, with a refresh between the two
            window.dispatch_event(WindowEvent::PointerMoved { position: pos(CTX_X, CTX_Y) });
            window.dispatch_event(WindowEvent::PointerPressed { position: pos(CTX_X, CTX_Y), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position: pos(CTX_X, CTX_Y), button: PointerEventButton::Left });
            tick(100);
            let at = pos(CTX_X - 34.0, Y16.with(|y| y.get()));
            window.dispatch_event(WindowEvent::PointerMoved { position: at });
            window.dispatch_event(WindowEvent::PointerPressed { position: at, button: PointerEventButton::Left });
            let old = models.row_data(0).unwrap();
            let fresh = ModelInfo { ctx_choices: ModelRc::new(VecModel::from(old.ctx_choices.iter().collect::<Vec<_>>())), ..old.clone() };
            let mut rows_now = vec![fresh];
            if keep {
                keep_lists(models, &mut rows_now);
            }
            if models.row_data(0).as_ref() != Some(&rows_now[0]) {
                models.set_row_data(0, rows_now.remove(0));
                slint::platform::update_timers_and_animations();
            }
            window.dispatch_event(WindowEvent::PointerReleased { position: at, button: PointerEventButton::Left });
            tick(100);
            let ok = picked.borrow().iter().any(|p| p.starts_with("model-ctx ") && p.ends_with("|16384"));
            window.dispatch_event(WindowEvent::PointerPressed { position: pos(5.0, 5.0), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position: pos(5.0, 5.0), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerExited);
            tick(100);
            ok
        };
        // direct: open Thinking, then click "Off" with different timings
        for (label, gap) in [("no gap", 0u64), ("40 ms gap", 40), ("400 ms gap", 400)] {
            picked.borrow_mut().clear();
            window.dispatch_event(WindowEvent::PointerMoved { position: pos(244.0, 396.0) });
            window.dispatch_event(WindowEvent::PointerPressed { position: pos(244.0, 396.0), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position: pos(244.0, 396.0), button: PointerEventButton::Left });
            tick(300);
            window.dispatch_event(WindowEvent::PointerMoved { position: pos(236.0, 459.0) });
            tick(100);
            window.dispatch_event(WindowEvent::PointerPressed { position: pos(236.0, 459.0), button: PointerEventButton::Left });
            if gap > 0 { tick(gap); }
            window.dispatch_event(WindowEvent::PointerReleased { position: pos(236.0, 459.0), button: PointerEventButton::Left });
            tick(300);
            println!("click-test: {} Thinking › Off, {label}", if picked.borrow().iter().any(|p| p == "thinking off") { "ok    " } else { "FAIL  " });
            window.dispatch_event(WindowEvent::PointerPressed { position: pos(5.0, 5.0), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position: pos(5.0, 5.0), button: PointerEventButton::Left });
            tick(300);
        }
        // (a real window gets wider with what opens beside it; this one has to be told, or its lists drop down elsewhere)
        let size = window.size();
        window.set_size(slint::LogicalSize::new(PANEL_W + SIDE_W, ui.get_preferred_h()));
        b.set_qpage("contexts".into());
        tick(300);
        // a model's name opens its settings (to the left of the first dropdown)
        picked.borrow_mut().clear();
        window.dispatch_event(WindowEvent::PointerMoved { position: pos(410.0, CTX_Y) });
        window.dispatch_event(WindowEvent::PointerPressed { position: pos(410.0, CTX_Y), button: PointerEventButton::Left });
        window.dispatch_event(WindowEvent::PointerReleased { position: pos(410.0, CTX_Y), button: PointerEventButton::Left });
        tick(100);
        let there = b.get_qpage() == "model" && b.get_qback() == "contexts";
        click(SIDE_BACK, 30.0);
        say(there && b.get_qpage() == "contexts", "Back from a model leads to the list it was opened from");
        println!("click-test: {} a model's name opens its settings", if picked.borrow().iter().any(|p| p.starts_with("quick-sel ")) { "ok    " } else { "FAIL  " });
        // control: where are the choices? open, then click down the popup with no refresh until one is picked
        let mut found = None;
        for y in (60..520).step_by(8) {
            picked.borrow_mut().clear();
            window.dispatch_event(WindowEvent::PointerMoved { position: pos(CTX_X, CTX_Y) });
            window.dispatch_event(WindowEvent::PointerPressed { position: pos(CTX_X, CTX_Y), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position: pos(CTX_X, CTX_Y), button: PointerEventButton::Left });
            tick(100);
            let at = pos(CTX_X - 34.0, y as f32);
            window.dispatch_event(WindowEvent::PointerMoved { position: at });
            window.dispatch_event(WindowEvent::PointerPressed { position: at, button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position: at, button: PointerEventButton::Left });
            tick(100);
            let got = picked.borrow().iter().find(|p| p.starts_with("model-ctx ")).cloned();
            if let Some(g) = got {
                if g.ends_with("|16384") && found.is_none() {
                    println!("click-test: control (no refresh): y {y} picked {g}");
                    found = Some(y as f32);
                }
            }
            // make sure it's closed before the next try
            window.dispatch_event(WindowEvent::PointerPressed { position: pos(5.0, 5.0), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position: pos(5.0, 5.0), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerExited);
            tick(100);
            if found.is_some() {
                break; // stray clicks further down would change the panel (other dropdowns, the link)
            }
        }
        let Some(y16) = found else {
            println!("click-test: FAIL  no choice could be picked even with no refresh");
            b.on_choose(|_, _| {});
            return;
        };
        Y16.with(|y| y.set(y16));
        let first = click_with_refresh(true);
        let before = click_with_refresh(false);
        let after = click_with_refresh(true);
        println!("click-test: {} picking 16K with the list kept, run first", if first { "ok    " } else { "FAIL  " });
        println!("click-test: {} picking 16K with a new list mid-click (the old way: expected to fail)", if before { "picked" } else { "lost  " });
        println!("click-test: {} picking 16K with the list kept (the fix)", if after { "ok    " } else { "FAIL  " });
        b.on_choose(|_, _| {});
        b.set_qpage("".into());
        window.set_size(size);
        // the settings view's title drags the panel; its buttons don't
        let drags: Rc<Cell<u32>> = Rc::default();
        let d2 = drags.clone();
        b.on_drag(move || d2.set(d2.get() + 1));
        let was = b.get_opt_movable();
        b.set_opt_movable(true);
        b.set_view("settings".into());
        tick(300);
        let press = |x: f32| {
            drags.set(0);
            window.dispatch_event(WindowEvent::PointerMoved { position: pos(x, 30.0) });
            window.dispatch_event(WindowEvent::PointerPressed { position: pos(x, 30.0), button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position: pos(x, 30.0), button: PointerEventButton::Left });
            tick(100);
            drags.get()
        };
        let (title, back) = (press(150.0), press(28.0));
        println!("click-test: {} the Settings title drags the panel, Back doesn't", if title == 1 && back == 0 && b.get_view() == "main" { "ok    " } else { "FAIL  " });
        b.set_opt_movable(was);
        b.set_view("main".into());
        tick(300);
    }

    /// Render the window as it is now to a PNG.
    fn picture(window: &Rc<MinimalSoftwareWindow>, file: &std::path::Path) {
        let (w, h) = (window.size().width, window.size().height);
        let mut buf = vec![slint::Rgb8Pixel::default(); (w * h) as usize];
        window.request_redraw();
        window.draw_if_needed(|r| { r.render(&mut buf, w as usize); });
        let mut enc = png::Encoder::new(std::io::BufWriter::new(std::fs::File::create(file).unwrap()), w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let bytes: Vec<u8> = buf.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        enc.write_header().unwrap().write_image_data(&bytes).unwrap();
    }

    /// Settings › Panel's editor with a simulated mouse: picks things up, carries them, drops them, lets go with
    /// Esc, clicks and uses the keyboard, against the same code the app runs. Pictures of two moments mid-drag.
    fn drag_test(ui: &PanelWindow, window: &Rc<MinimalSoftwareWindow>, now: &Rc<Cell<Duration>>, settings: &Settings, blocks: &Rc<VecModel<EditBlock>>, dir: &std::path::Path) {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use std::cell::RefCell;
        struct State { s: Settings, drag: Option<PanelDrag>, chosen: Vec<String> }
        let st = Rc::new(RefCell::new(State { s: settings.clone(), drag: None, chosen: vec![] }));
        let b = ui.global::<Bridge>();
        let show = {
            let (weak, blocks) = (ui.as_weak(), blocks.clone());
            move |st: &State| editor_state(&weak.unwrap().global::<Bridge>(), &blocks, &st.s, st.drag.as_ref(), "", false)
        };
        let show = Rc::new(show);
        let (s2, sh) = (st.clone(), show.clone());
        b.on_edit_move(move |k, x, y| {
            let mut st = s2.borrow_mut();
            let next = drag_step(&st.s, st.drag.as_ref(), &k, x, y);
            st.drag = Some(next);
            sh(&st);
        });
        let (s2, sh) = (st.clone(), show.clone());
        b.on_edit_drop(move || {
            let mut st = s2.borrow_mut();
            if let Some(d) = st.drag.take() { d.now.save_to(&mut st.s); }
            sh(&st);
        });
        let (s2, sh) = (st.clone(), show.clone());
        b.on_edit_cancel(move || { let mut st = s2.borrow_mut(); st.drag = None; sh(&st); });
        let s2 = st.clone();
        b.on_choose(move |k, v| s2.borrow_mut().chosen.push(format!("{k} {v}")));
        let tick = |ms: u64| for _ in 0..(ms / 20).max(1) {
            now.set(now.get() + Duration::from_millis(20));
            slint::platform::update_timers_and_animations();
        };
        let (ox, oy) = (b.get_edit_ox(), b.get_edit_oy());
        let centre = |key: &str| { let r = blocks.iter().find(|r| r.key == key).unwrap(); (ox + r.x + r.w / 2.0, oy + r.y + r.h / 2.0) };
        let at = |p: (f32, f32)| window.dispatch_event(WindowEvent::PointerMoved { position: slint::LogicalPosition::new(p.0, p.1) });
        let down = |p: (f32, f32)| window.dispatch_event(WindowEvent::PointerPressed { position: slint::LogicalPosition::new(p.0, p.1), button: PointerEventButton::Left });
        let up = |p: (f32, f32)| window.dispatch_event(WindowEvent::PointerReleased { position: slint::LogicalPosition::new(p.0, p.1), button: PointerEventButton::Left });
        let carry = |from: (f32, f32), to: (f32, f32)| {
            at(from);
            down(from);
            for i in 1..=12 {
                let t = i as f32 / 12.0;
                at((from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t));
                tick(20);
            }
        };
        let arr = || arrange::Arrangement::of(&st.borrow().s);
        let check = |what: &str, ok: bool| println!("drag-test: {} {what}", if ok { "ok  " } else { "FAIL" });

        let start = arr();
        let (from, to) = (centre(&start.nums[0]), centre(&start.nums[2]));
        carry(from, to);
        tick(200);
        check("while dragging, the others have already made room", blocks.iter().find(|r| r.key == start.nums[1]).unwrap().x < 40.0 && b.get_edit_drag() == start.nums[0].as_str());
        picture(window, &dir.join("drag-tile.png"));
        up(to);
        tick(200);
        check("a tile dropped on the third place lands there", arr().nums[2] == start.nums[0] && b.get_edit_drag() == "");

        let before = arr();
        let bar = before.bars[1].clone();
        let to = centre(&before.nums[4]);
        carry(centre(&bar), to);
        tick(200);
        picture(window, &dir.join("drag-bar-to-number.png"));
        up(to);
        tick(200);
        check("a bar dropped among the numbers becomes a number", arr().nums.contains(&bar) && !arr().bars.contains(&bar));

        let before = arr();
        let key = before.nums[0].clone();
        carry(centre(&key), (ox + 420.0, oy + 120.0));
        up((ox + 420.0, oy + 120.0));
        tick(200);
        check("dropped on the shelf, it's hidden", arr().find(&key).0 == arrange::Zone::Shelf);
        let to = centre(&arr().nums[1]);
        carry(centre(&key), to);
        up(to);
        tick(200);
        check("dragged back off the shelf, it's on the panel", arr().nums.get(1) == Some(&key));

        let before = arr();
        carry(centre(&before.nums[0]), centre(&before.nums[3]));
        window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        tick(40);
        up(centre(&before.nums[3]));
        tick(200);
        check("Esc mid-drag puts everything back", arr() == before && b.get_edit_drag() == "");

        let b0 = before.btns.clone();
        let to = centre(&b0[1]);
        carry(centre(&b0[0]), to);
        up(to);
        tick(200);
        check("the bottom buttons swap", arr().btns == vec![b0[1].clone(), b0[0].clone()]);

        let p = centre(&before.nums[0]);
        st.borrow_mut().chosen.clear();
        at(p);
        down(p);
        up(p);
        tick(60);
        check("a plain click picks it, nothing moves", b.get_item_sel() == before.nums[0].as_str() && arr().nums == before.nums);
        window.dispatch_event(WindowEvent::KeyPressed { text: Key::RightArrow.into() });
        window.dispatch_event(WindowEvent::KeyPressed { text: Key::Delete.into() });
        tick(40);
        let c = st.borrow().chosen.clone();
        check("arrow keys and Delete reach it", c.contains(&format!("edit-nudge {}|1", before.nums[0])) && c.contains(&format!("edit-hide {}", before.nums[0])));
        window.dispatch_event(WindowEvent::PointerExited);
        b.on_choose(|_, _| {});
        tick(100);
    }

    pub fn run(dir: PathBuf) {
        let _ = std::fs::create_dir_all(&dir);
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let now = Rc::new(Cell::new(Duration::from_secs(1)));
        slint::platform::set_platform(Box::new(Headless { window: window.clone(), now: now.clone() })).unwrap();
        if std::env::args().any(|a| a == "--list") {
            let w = ListWindow::new().unwrap();
            w.show().unwrap();
            window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 1.25 });
            let b = w.global::<Bridge>();
            b.set_max_h(700.0);
            b.set_model("llama:a".into());
            let m = |id: &str, label: &str, short: &str, pinned: bool| ModelInfo { name: id.into(), label: label.into(), short: short.into(), group: "llama.cpp".into(), pinned, need: "~11.3 GB VRAM + ~6.8 GB RAM".into(), ..Default::default() };
            b.set_models(ModelRc::new(VecModel::from(vec![m("llama:a", "gpt-oss-20b", "64K · llama.cpp", true), m("llama:b", "Gemma4-26B-A4B-QAT", "256K · llama.cpp", false), ModelInfo { group: "Jan".into(), ..m("c", "other", "", false) }])));
            b.set_models_folder("llama.cpp".into());
            for (file, tip) in [("list.png", ""), ("list-tip.png", "Gemma4-26B-A4B-QAT\nllama.cpp · 256K\nNeeds ~11.3 GB VRAM + ~6.8 GB RAM")] {
                w.global::<TipState>().set_text(tip.into());
                w.global::<TipState>().set_shown(!tip.is_empty());
                let h = w.get_want_h();
                window.set_size(slint::LogicalSize::new(LIST_W, h));
                slint::platform::update_timers_and_animations();
                picture(&window, &dir.join(file));
                println!("list: {h} high");
            }
            return;
        }
        let scale = 1.25f32;
        window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: scale });
        let ui = PanelWindow::new().unwrap();
        ui.show().unwrap();
        let b = ui.global::<Bridge>();
        wire_ctx(&b);
        b.set_subtitle("qwen4-35b".into());
        b.set_error_title("The model didn't start".into());
        b.set_error_text("error: the engine exited before it was ready (see the log)".into());
        b.set_opt_opencode(true);
        b.set_opt_notify(true);
        b.set_opt_autostart(true);
        b.set_opt_signin(true);
        b.set_opt_idle(10);
        b.set_opt_memory_alert(true);
        b.set_opt_memory_pct(90);
        b.set_opt_slowdown_alert(true);
        b.set_about_preset(PRESET.into());
        b.set_about_server("http://127.0.0.1:8080".into());
        b.set_about_strata(r"C:\Users\you\AppData\Local\Strata\terminal\current\bin\strata.cmd".into());
        b.set_app_dir(r"C:\Users\you\AppData\Local\Programs\QwkTray".into());
        b.set_preview_color(icons::preview(icons::Style::Color, "ready", 0.95));
        b.set_preview_pie(icons::preview(icons::Style::Pie, "ready", 0.62));
        // readings: the example (ready), the same under strain (slow), and Qwen off (down)
        let (ready, ready_speed) = monitor::example();
        let (mut slow, mut slow_speed) = monitor::example();
        slow.ram = sys::Ram { used: 31.2, total: 32.0 };
        slow.spill = 1.2;
        slow_speed.tested = Some(45.0);
        if let Some(m) = slow.metrics.as_mut() {
            let mut r = m.requests[0].clone();
            r.id = "slow".into();
            r.decode_tok_s = Some(9.0);
            r.hit_rate = Some(0.71);
            r.file_mb = Some(900.0);
            r.context = 48_000;
            m.requests.insert(0, r);
            slow_speed.update(m);
        }
        let down = Sample { gpu: Some(sys::Gpu { used: 1.1, total: 12.0, temp: None, hotspot: None, util: None }), ram: sys::Ram { used: 14.2, total: 32.0 }, ..Default::default() };
        let main_style = Settings::default();
        let mut bars_style = Settings::default();
        bars_style.bar_style = "bars".into();
        bars_style.items.retain(|i| i.key != "last");
        bars_style.fit_caps();
        let mut row_style = Settings::default();
        row_style.small_style = "row".into();
        let mut perf_style = Settings::default();
        if let Some(i) = perf_style.items.iter_mut().find(|i| i.key == "requests") {
            *i = config::PanelItem::new("perf", false);
        }
        let mut perfbar_style = Settings::default();
        if let Some(i) = perfbar_style.items.iter_mut().find(|i| i.key == "context") {
            *i = config::PanelItem { sub: true, ..config::PanelItem::new("perf", true) };
        }
        // no expert cache data (a llama.cpp model): the CPU's temperature there, its load for the context bar
        let mut other_style = Settings::default();
        for i in other_style.items.iter_mut() {
            match i.key.as_str() {
                "cache" => i.other = "cputemp".into(),
                "context" => i.other = "cpu".into(),
                _ => {}
            }
        }
        let mut known_speed = Speed::new();
        known_speed.remembered = Some(51.0);
        let split = |small: &str, form: &str| Settings { bar_split: true, small_style: small.into(), mini_form: form.into(), mini_stats: vec!["vram".into(), "ram".into()], ..Default::default() };
        let (split_row, split_stack, split_pie) = (split("row", "bar"), split("stack", "bar"), split("pie", "pie"));
        let mut unloaded = monitor::example().0;
        unloaded.metrics = None;
        unloaded.models = None;
        let mut perf_speed = monitor::example().1;
        perf_speed.tested = Some(43.0);
        let mut pie_style = Settings::default();
        pie_style.small_style = "pie".into();
        let mut btn_style = Settings::default();
        btn_style.buttons = vec!["chat".into()];
        let mut square_style = Settings::default();
        square_style.close_on_blur = false;
        square_style.mini_widget = true;
        square_style.mini_shape = "square".into();
        square_style.mini_stats = vec!["status".into(), "vram".into()];
        let mut close_style = Settings::default();
        close_style.close_on_blur = true;
        let mut shrink_style = square_style.clone();
        shrink_style.mini_on_blur = true;
        let mut barmini_style = square_style.clone();
        barmini_style.mini_shape = "row".into();
        barmini_style.mini_form = "bar".into();
        barmini_style.mini_stats = vec!["status".into(), "vram".into()];
        let mut piesq_style = square_style.clone();
        piesq_style.mini_form = "pie".into();
        piesq_style.mini_logo = "color".into();
        let mut iconpie_style = square_style.clone();
        iconpie_style.mini_shape = "icon".into();
        iconpie_style.mini_form = "pie".into();
        iconpie_style.mini_stats = vec!["vram".into()];
        let mut icon_style = square_style.clone();
        icon_style.mini_shape = "icon".into();
        let mut mini_style = Settings::default();
        mini_style.close_on_blur = false;
        mini_style.mini_widget = true;
        mini_style.mini_stats = vec!["status".into(), "vram".into()];
        type Shot<'s> = (&'s str, &'s str, &'s str, bool, &'s str);
        let shots: &[Shot] = &[
            ("ready", "main", "", false, "ready"),
            ("ready", "main", "", false, "slow"),
            ("unloaded", "main", "", false, "down"),
            ("starting", "main", "", false, "down"),
            ("loading", "main", "", false, "progress"),
            ("ready", "main", "", false, "waiting"),
            ("down", "full", "welcome", false, "first"),
            ("down", "full", "welcome", true, "found"),
            ("down", "full", "get", false, "first"),
            ("ready", "full", "get", true, "busy"),
            ("ready", "full", "get", false, "error"),
            ("error", "main", "", false, "down"),
            ("ready", "menu", "", false, "ready"),
            ("ready", "settings", "general", false, "ready"),
            ("ready", "settings", "panel", false, "ready"),
            ("ready", "full", "panel", false, "sel"),
            ("ready", "settings", "icon", false, "ready"),
            ("ready", "settings", "alerts", false, "ready"),
            ("ready", "main", "", false, "bars"),
            ("ready", "settings", "panel", false, "bars"),
            ("ready", "main", "", true, "ready"),
            ("ready", "settings", "panel", true, "ready"),
            ("ready", "main", "", false, "row"),
            ("ready", "main", "", false, "pie"),
            ("ready", "main", "", false, "slowpie"),
            ("ready", "main", "", false, "slowbars"),
            ("ready", "mini", "", false, "slowmini"),
            ("ready", "settings", "panel", false, "pie"),
            ("ready", "main", "", false, "models"),
            ("ready", "main", "", false, "models-jan"),
            ("ready", "main", "", false, "models-left"),
            ("ready", "main", "", false, "models-pins"),
            ("ready", "main", "", false, "models-arrange"),
            ("ready", "main", "", false, "models-ctx"),
            ("ready", "main", "", false, "models-ctxsub"),
            ("ready", "main", "", false, "models-folderctx"),
            ("ready", "main", "", false, "rename"),
            ("ready", "menu", "", false, "btn"),
            ("ready", "menu", "", false, "openin"),
            ("ready", "mini", "", false, "square"),
            ("unloaded", "mini", "", false, "iconmini"),
            ("ready", "settings", "icon", false, "square"),
            ("ready", "settings", "icon", false, "closeblur"),
            ("ready", "mini", "", false, "barmini"),
            ("ready", "mini", "", false, "piesq"),
            ("ready", "mini", "", false, "iconpie"),
            ("ready", "settings", "icon", false, "barmini"),
            ("ready", "settings", "icon", false, "piesq"),
            ("ready", "settings", "general", false, "share"),
            ("ready", "settings", "icon", false, "shrink"),
            ("ready", "settings", "icon", true, "iconmini"),
            ("ready", "settings", "icon", false, "ready-names"),
            ("ready", "main", "", false, "btn"),
            ("ready", "settings", "models", false, "ready"),
            ("ready", "settings", "models", false, "msel"),
            ("ready", "full", "models", false, "msel"),
            ("ready", "full", "models", false, "nsel"),
            ("ready", "full", "models", false, "default"),
            ("ready", "full", "models", true, "none"),
            ("ready", "full", "devices", true, "two-off"),
            ("ready", "settings", "models", true, "default"),
            ("ready", "full", "general", false, "default"),
            ("ready", "full", "models", false, "hsel"),
            ("ready", "full", "models", false, "bench"),
            ("ready", "main", "", false, "perf"),
            ("ready", "main", "", false, "perfbar"),
            ("ready", "full", "guide", false, "ready"),
            ("ready", "full", "guide", false, "page2"),
            ("ready", "full", "network", false, "direct"),
            ("ready", "settings", "models", true, "lsel"),
            ("ready", "settings", "models", false, "ssel"),
            ("ready", "settings", "models", false, "dsel"),
            ("ready", "main", "", false, "gpu"),
            ("ready", "full", "general", false, "ready"),
            ("ready", "full", "general", false, "lost"),
            ("ready", "settings", "general", false, "short"),
            ("down", "menu", "", false, "halted"),
            ("down", "main", "", false, "halted"),
            ("ready", "full", "network", false, "hold"),
            ("unloaded", "main", "", false, "tabs"),
            ("ready", "main", "", false, "tabs2"),
            ("ready", "main", "", true, "tabs"),
            ("ready", "settings", "", false, "q-start"),
            ("ready", "settings", "", false, "q-models"),
            ("ready", "settings", "", false, "q-models-edit"),
            ("ready", "settings", "", true, "q-models-light"),
            ("ready", "settings", "", false, "q-models-switch"),
            ("ready", "settings", "", false, "q-models-default"),
            ("ready", "settings", "", false, "q-models-services"),
            ("ready", "settings", "", false, "q-models-contexts"),
            ("ready", "settings", "", false, "q-models-model"),
            ("ready", "settings", "", false, "q-models-none"),
            ("ready", "settings", "", false, "q-models-set"),
            ("ready", "settings", "", true, "q-models-left"),
            ("ready", "settings", "", false, "q-look"),
            ("ready", "settings", "", true, "q-alerts"),
            ("ready", "full", "models", false, "ssel"),
            ("ready", "full", "models", false, "wsel"),
            ("ready", "full", "models", false, "folders"),
            ("ready", "full", "models", false, "lsel"),
            ("ready", "full", "models", true, "lsel-b"),
            ("ready", "full", "models", true, "bsel"),
            ("ready", "full", "models", false, "bsel"),
            ("ready", "full", "models", false, "dsel"),
            ("ready", "full", "alerts", false, "ready"),
            ("ready", "full", "extensions", false, "ready"),
            ("ready", "full", "extensions", false, "temp-ask"),
            ("ready", "full", "extensions", true, "temp-on"),
            ("ready", "full", "network", false, "ready"),
            ("ready", "full", "devices", false, "two-new"),
            ("ready", "full", "devices", true, "two-code"),
            ("ready", "full", "devices", false, "two"),
            ("ready", "main", "", false, "two-guest"),
            ("ready", "main", "", true, "two-out"),
            ("ready", "main", "", false, "two-idle"),
            ("ready", "main", "", false, "two-paused"),
            ("ready", "full", "devices", true, "two-server"),
            ("ready", "full", "devices", false, "two-client"),
            ("ready", "full", "claude", false, "share"),
            ("ready", "full", "icon", false, "ready"),
            ("ready", "full", "panel", true, "ready"),
            ("ready", "full", "panel", false, "other"),
            ("unloaded", "main", "", false, "known"),
            ("unloaded", "main", "", false, "stand-in"),
            ("unloaded", "main", "", false, "splitoff"),
            ("ready", "main", "", false, "split"),
            ("ready", "main", "", true, "split"),
            ("ready", "main", "", false, "splitstack"),
            ("ready", "main", "", true, "splitpie"),
            ("ready", "mini", "", false, "split"),
            ("ready", "mini", "", false, "splitpie"),
            ("ready", "full", "panel", false, "split"),
            ("ready", "settings", "icon", false, "mini"),
            ("ready", "mini", "", false, "mini"),
            ("unloaded", "mini", "", false, "mini"),
            ("ready", "mini", "", true, "mini"),
        ];
        let edit_blocks: Rc<VecModel<EditBlock>> = Rc::default();
        for (status, view, tab, light, data) in shots {
            ui.global::<Theme>().set_dark(!light);
            b.set_status((*status).into());
            b.set_models_entered(false); // left on by the hover test, it closes the menu
            let (f, t) = if *data == "progress" { setups::progress(26.0, Some(48.0)) } else { (-1.0, String::new()) };
            b.set_load_frac(f);
            b.set_load_text(t.as_str().into());
            b.set_setup_done(*data != "first");
            b.set_lost(if *data == "lost" { lost_text("trailing comma at line 41 column 3", Some("tray-settings.damaged-2026-01-02.json")) } else { String::new() }.into());
            let place = |i: usize, want: bool, state: i32, result: &str| {
                let p = setup::PLACES[i];
                PlaceRow { key: p.0.into(), label: p.1.into(), what: p.2.into(), place: p.3.into(), want, state, result: result.into() }
            };
            b.set_places(ModelRc::new(VecModel::from(if *data == "first" {
                (0..4).map(|i| place(i, true, 0, "")).collect::<Vec<_>>()
            } else {
                vec![place(0, true, 1, "2 models"), place(1, true, 2, "not found"), place(2, true, 1, "4 models"), place(3, false, 0, "")]
            })));
            if *tab == "get" {
                get_ui::example(&b, data);
            }
            let settings = match *data {
                "bars" | "slowbars" => &bars_style,
                "slowmini" => &mini_style,
                "row" => &row_style,
                "perf" => &perf_style,
                "other" | "stand-in" => &other_style,
                "split" | "splitoff" => &split_row,
                "splitstack" => &split_stack,
                "splitpie" => &split_pie,
                "perfbar" => &perfbar_style,
                "pie" | "slowpie" => &pie_style,
                "mini" => &mini_style,
                "btn" => &btn_style,
                "square" => &square_style,
                "barmini" => &barmini_style,
                "piesq" => &piesq_style,
                "iconpie" => &iconpie_style,
                "closeblur" => &close_style,
                "shrink" => &shrink_style,
                "iconmini" => &icon_style,
                _ => &main_style,
            };
            let (sample, speed, live) = match *data {
                "slow" | "slowpie" | "slowbars" | "slowmini" | "perfbar" => (&slow, &slow_speed, true),
                "perf" => (&ready, &perf_speed, true),
                "known" | "stand-in" | "splitoff" => (&unloaded, &known_speed, true),
                "down" => (&down, &Speed::new(), false),
                _ => (&ready, &ready_speed, true),
            };
            let v = monitor::build(settings, sample, speed, *status == "ready", live);
            let tip = ui.global::<TipState>();
            tip.set_shown(data.starts_with("perf"));
            if data.starts_with("perf") {
                tip.set_text(v.tiles.iter().find(|t| t.key == "speed").map(|t| t.tip.clone()).unwrap_or_default());
                tip.set_x(120.0);
                tip.set_below(250.0);
                tip.set_above(180.0);
                tip.set_pinged(true);
            }
            b.set_has_main(v.main.is_some());
            if let Some(m) = v.main {
                b.set_main_bar(m);
            }
            b.set_bars(ModelRc::new(VecModel::from(v.bars)));
            b.set_tiles(ModelRc::new(VecModel::from(v.tiles)));
            // model tabs: the text model with Breeze (tabs2), or four models with ComfyUI's tab open (tabs)
            let mt = |k: &str, l: &str, on: bool| PinInfo { key: k.into(), label: l.into(), on };
            let all_tabs = match *data {
                "tabs" => vec![mt("", "gpt-oss-20b", false), mt("breeze", "Breeze", true), mt("drama-3", "Drama 3", true), mt("comfyui", "ComfyUI", true)],
                "tabs2" => vec![mt("", "Qwen4 35B", true), mt("breeze", "Breeze", true)],
                _ => vec![],
            };
            let sel = if *data == "tabs" { "comfyui" } else { "" };
            let (shown, more) = monitor::split_tabs(all_tabs, |t| t.key.to_string(), sel, 3);
            b.set_mtabs(ModelRc::new(VecModel::from(shown)));
            b.set_mtabs_more(ModelRc::new(VecModel::from(more)));
            b.set_mtab(sel.into());
            if *data == "tabs" {
                let u = monitor::ModelUse { vram: Some(8.9), ram: Some(2.4), uptime_s: Some(5400.0), requests: 3, last_ago_s: Some(95.0), last_ms: Some(37_800), port: 8188, ..Default::default() };
                let mv = monitor::model_view(settings, sample, &u);
                b.set_has_main(mv.main.is_some());
                if let Some(m) = mv.main {
                    b.set_main_bar(m);
                }
                b.set_bars(ModelRc::new(VecModel::from(mv.bars)));
                b.set_tiles(ModelRc::new(VecModel::from(mv.tiles)));
            }
            panel_settings(&b, settings);
            let sel = match *data { "sel" => "speed", "other" => "cache", _ => "" };
            b.set_item_sel(sel.into());
            editor_state(&b, &edit_blocks, settings, None, sel, *data == "sel");
            b.set_bar_label_w(v.label_w);
            b.set_mini_stats(ModelRc::new(VecModel::from(v.mini)));
            b.set_mini_status(true);
            b.set_mini(*view == "mini");
            b.set_opt_close_on_blur(settings.close_on_blur);
            b.set_opt_mini_widget(settings.mini_widget);
            b.set_opt_mini_shape(settings.mini_shape.clone().into());
            b.set_opt_mini_form(settings.mini_form.clone().into());
            b.set_opt_mini_logo(settings.mini_logo.clone().into());
            b.set_opt_mini_blur(settings.mini_on_blur);
            b.set_mini_keys(ModelRc::new(VecModel::from(
                MINI_KEYS.iter().filter(|(k, _)| settings.shows(k)).map(|(k, l)| PinInfo { key: (*k).into(), label: (*l).into(), on: settings.mini_stats.iter().any(|m| m == k) }).collect::<Vec<_>>(),
            )));
            set_buttons(&b, settings);
            set_words(&b, &settings);
            b.set_has_tailscale(true);
            let sharing = *data == "share";
            b.set_opt_share_tailnet(sharing);
            b.set_opt_share_lan(sharing);
            b.set_share_tailnet_url(if sharing { "http://my-pc.example.ts.net:8080/v1".into() } else { "".into() });
            b.set_share_lan_url(if sharing { "http://192.168.1.20:8080/v1".into() } else { "".into() });
            b.set_opt_port(if sharing { "18080".into() } else { "8080".into() });
            b.set_model(PRESET.into());
            let mi = |name: &str, label: &str, detail: &str, hidden: bool, llama: bool, ctx: i32| ModelInfo {
                name: name.into(),
                label: label.into(),
                custom: label != name.trim_start_matches("llama:"),
                detail: detail.into(),
                hidden,
                llama,
                basalt: Default::default(),
                ctx,
                moe: llama,
                path: if llama { r"C:\Users\you\AppData\Roaming\Jan\data\llamacpp\models\Qwen4-35B-A3B-Uncensored-Aggressive-Q4_K_M\model.gguf".into() } else { "".into() },
                restart: (!llama && *data == "msel") || (name == PRESET && *data == "q-models"),
                kind: "text".into(),
                policy: if name == PRESET && *data == "default" { "keep".into() } else { "auto".into() },
                large: true,
                idle: -1,
                loaded: name == PRESET,
                installed: true,
                experts: -1,
                vram: "~11 GB VRAM".into(),
                layers: 0,
                moe_layers: 0,
                moe_suggest: -1,
                group: if !llama { "Strata".into() } else if detail.contains("from Jan") { "Jan".into() } else { "llama.cpp".into() },
                pinned: false,
                senses: if llama { 1 } else { 0 }, senses_ram: false, senses_title: "Pictures and sound".into(), senses_note: "Takes about 0.9 GB".into(),
                tested: if llama { "48 tok/s".into() } else { "".into() }, tested_note: if llama { "Measured 2026-12-22".into() } else { "".into() }, tested_now: if llama { "Last answer: 28 tok/s with 41.3K tokens in use, 58% of that".into() } else { "".into() }, testing: false, picked: llama, queued: false, failed: "".into(), of_best: if llama { 0.8 } else { 0.0 }, sees: name.contains("Gemma") || !llama, hears: name.contains("Gemma"), tools: true, thinks: !llama, loading: false, slowed: true, cpu: false,
                vram_est: if llama { "~10.9 GB".into() } else { "~0.7 GB".into() },
                short: if llama { "32K · llama.cpp".into() } else { "64K · Strata · qwen4-35b-a3b UD-Q4_K_M".into() },
                mem_tip: "".into(),
                external: false,
                start_file: "".into(),
                need: if llama { "~9.5 GB VRAM".into() } else { "~11.0 GB VRAM + ~21.9 GB RAM".into() },
                ctx_choices: ModelRc::new(VecModel::from(ctx_choices(if llama { 262144 } else { 1048576 }, ctx as u32,
                    |c| Some(if llama { 8.0 + c as f64 / 50000.0 } else { c as f64 / 90000.0 })))),
                setups: if llama { ModelRc::new(VecModel::from(vec![
                    SetupRow { name: "fast".into(), detail: "16K · all experts in RAM".into(), on: true },
                    SetupRow { name: "long".into(), detail: "128K · 34 expert layers in RAM".into(), on: false },
                ])) } else { ModelRc::default() },
                max_ctx: if llama { 262144 } else { 1048576 },
                mem_base: if llama { 7.4 } else { 32.3 }, kv_full: 0.032, kv_swa: 0.0, kv_window: 0, layer_gb: if llama { 0.47 } else { 0.0 }, app_ctx: if llama || *data != "default" { "".into() } else { "QwkChat has it running with 128K for now".into() },
                default_ctx: if llama { 262144 } else { 131072 },
            };
            let svc = |name: &str, label: &str, kind: &str, detail: &str, loaded: bool, installed: bool, large: bool, experts: i32| ModelInfo {
                name: name.into(), label: label.into(), custom: false, detail: detail.into(), hidden: false, llama: false, basalt: Default::default(), ctx: 0, moe: false,
                path: if installed { r"C:\AI\breeze-tts\breeze-tts-2-q8_0.gguf".into() } else { r"C:\AI\audio.cpp\audiocpp_server.exe · C:\AI\drama-3\drama-3-backbone-4bit-experts-Q4_K_S.gguf".into() },
                restart: false, kind: kind.into(), policy: if name == "breeze" { "keep".into() } else { "auto".into() }, large, idle: 10, loaded, installed, experts,
                vram: if large { "~10 GB VRAM, ~14 GB RAM".into() } else { "~4 GB VRAM, ~2 GB RAM".into() },
                layers: 0,
                moe_layers: 0,
                moe_suggest: -1,
                group: "".into(),
                pinned: false,
                senses: 0, senses_ram: false, senses_title: "".into(), senses_note: "".into(), tested: "".into(), tested_note: "".into(), tested_now: "".into(), testing: false, picked: false, queued: false, failed: "".into(), of_best: 0.0, sees: false, hears: false, tools: false, thinks: false, loading: false, slowed: false, cpu: kind == "hearing",
                vram_est: "".into(),
                short: "".into(),
                mem_tip: "".into(),
                need: "".into(),
                external: name == "swarmui",
                start_file: if name == "swarmui" { r"C:\Apps\SwarmUI\launch-windows.bat".into() } else { "".into() },
                ctx_choices: ModelRc::default(),
        setups: ModelRc::default(),
                max_ctx: 0,
                mem_base: 0.0, kv_full: 0.0, kv_swa: 0.0, kv_window: 0, layer_gb: 0.0, app_ctx: "".into(),
                default_ctx: 0,
            };
            let services = vec![
                svc("breeze", "Breeze", "voice", "Voice · fast · Breeze-TTS-2 · ~4 GB VRAM · loaded", true, true, false, -1),
                svc("drama-3", "Drama 3", "voice", "Voice · high quality · audio.cpp · not installed", false, false, true, 24),
                svc("comfyui", "ComfyUI", "image", "Images · ComfyUI · ~8 GB VRAM", false, true, true, -1),
                svc("swarmui", "SwarmUI", "image", "Images · SwarmUI · ~8 GB VRAM", false, true, true, -1),
                svc("parakeet", "Parakeet", "hearing", "Speech to text · audio.cpp · on the CPU", false, true, false, -1),
            ];
            b.set_services(ModelRc::new(VecModel::from(services.clone())));
            b.set_gpu_chips(ModelRc::new(VecModel::from(if *data == "gpu" { vec![PinInfo { key: "breeze".into(), label: "Breeze".into(), on: true }] } else { vec![] })));
            b.set_gateway_url("http://127.0.0.1:8090/v1".into());
            b.set_claude_installed(true);
            b.set_claude_mcp(*data == "share");
            b.set_opt_mcp(*data == "share");
            b.set_opt_mcp_images("image".into());
            b.set_opt_hold(5);
            b.set_opt_default_back(5);
            b.set_default_name(if matches!(*data, "default" | "q-models-set") { "Qwen4 35B".into() } else { "".into() });
            b.set_default_id(if matches!(*data, "default" | "q-models-set") { PRESET.into() } else { "".into() });
            b.set_default_standby(true);
            b.set_opt_default_rest("standby".into());
            b.set_opt_model_sort_key(if *data == "default" { "size".into() } else { "".into() });
            b.set_opt_share_usage(true);
            b.set_app_test("SwarmUI answered: 12 models".into());
            b.set_app_state(2);
            b.set_wait_n(if *data == "waiting" { "1".into() } else { "".into() });
            b.set_wait_text("OpenCode is waiting for qwen4-35b-q4".into());
            b.set_wait_for("Qwen Chat is still using the GPU".into());
            b.set_halted(*data == "halted");
            b.set_output_dir(r"C:\Users\you\QwkTray".into());
            let pick = |k: &str, l: &str, on: bool| PinInfo { key: k.into(), label: l.into(), on };
            let picks = vec![pick(PRESET, "Qwen4 35B", false), pick("qwen4-35b-q4", "qwen4-35b-q4", false), pick("llama:gpt-oss-20b", "gpt-oss-20b", true),
                             pick("breeze", "Breeze", true), pick("drama-3", "Drama 3", true), pick("comfyui", "ComfyUI", false)];
            b.set_mcp_rows(ModelRc::new(VecModel::from(picks.chunks(3).map(|c| PinRow { items: ModelRc::new(VecModel::from(c.to_vec())) }).collect::<Vec<_>>())));
            b.set_voice_models(ModelRc::new(VecModel::from(vec![pick("breeze", "Breeze", true), pick("drama-3", "Drama 3", false)])));
            let all = vec![
                mi(PRESET, "Qwen4 35B", "Strata · qwen4-35b-a3b Compact · 64K", false, false, 65536),
                mi("qwen4-35b-q4", "qwen4-35b-q4", "Strata · qwen4-35b-a3b UD-Q4_K_M · 64K", false, false, 65536),
                mi("llama:qwen4-q4km", "qwen4-q4km", "llama.cpp · 16K · experts in RAM", true, true, 16384),
                mi("llama:Gemma4-12B-QAT-Q4_K_M", "Gemma4-12B-QAT", "llama.cpp · 32K · from Jan", false, true, 32768),
            ];
            b.set_models(ModelRc::new(VecModel::from(all.iter().filter(|m| !m.hidden).cloned().map(|mut m| { if m.name.as_str() == "qwen4-35b-q4" && matches!(*data, "models-pins" | "models-arrange" | "models-ctx" | "models-ctxsub" | "models-folderctx") { m.pinned = true; } m }).collect::<Vec<_>>())));
            b.set_all_models(ModelRc::new(VecModel::from(all.clone())));
            let pins = matches!(*data, "models-pins" | "models-arrange" | "models-ctx" | "models-ctxsub" | "models-folderctx");
            let mut shown: Vec<ModelInfo> = all.iter().filter(|m| !m.hidden).cloned().collect();
            if pins {
                shown[1].pinned = true;
            }
            let order: Vec<String> = if pins { vec!["Strata".into(), "Jan".into(), "Coding".into()] } else { vec![] };
            let (groups, cur) = model_groups(&shown, PRESET, &order, &["Strata".to_string(), "llama.cpp".to_string(), "Jan".to_string()]);
            b.set_pinned_models(ModelRc::new(VecModel::from(shown.iter().filter(|m| m.pinned).cloned().collect::<Vec<_>>())));
            b.set_arranging(*data == "models-arrange");
            let ctx = match *data { "models-ctx" | "models-ctxsub" => "model", "models-folderctx" => "folder", _ => "" };
            b.set_ctx_kind(ctx.into());
            b.set_ctx_id(if ctx == "folder" { "Coding".into() } else { PRESET.into() });
            b.set_ctx_group("Strata".into());
            b.set_ctx_custom(true);
            b.set_ctx_sub(*data == "models-ctxsub");
            b.set_ctx_x(560.0);
            b.set_ctx_y(if ctx == "folder" { 200.0 } else { 70.0 });
            b.set_model_groups(ModelRc::new(VecModel::from(groups)));
            b.set_current_group(cur.clone().into());
            b.set_models_folder(if data.starts_with("models-") { "Jan".into() } else { cur.into() });
            b.set_models_open(*data == "models" || *data == "rename" || data.starts_with("models-"));
            b.set_naming(if *data == "nsel" { PRESET.into() } else { "".into() });
            b.set_renaming(if *data == "rename" { "qwen4-35b-q4".into() } else { "".into() });
            b.set_has_llama(true);
            set_guide(&b, "http://127.0.0.1:8090/v1");
            b.set_guide_page(if *data == "page2" { 1 } else { 0 });
            b.set_direct_open(*data == "direct");
            b.set_opt_ollama(true);
            b.set_tests_open(*data == "bench");
            b.set_tests_picked(2);
            b.set_model_sel(match *data { "msel" | "nsel" => PRESET.into(), "default" if *tab == "models" => PRESET.into(), "lsel" | "lsel-b" => "llama:qwen4-q4km".into(), "bsel" => "basalt:qwen4-nvfp4".into(), "ssel" => "breeze".into(), "dsel" => "drama-3".into(), "wsel" => "swarmui".into(), "hsel" => "parakeet".into(), _ => "".into() });
            b.set_ctx_setups(if *data == "models-ctx" { all[2].setups.clone() } else { ModelRc::default() });
            let mut lsel = all[2].clone();
            lsel.layers = 41;
            lsel.moe_layers = 30;
            lsel.moe_suggest = 28;
            // a Basalt model with everything its page can show
            let mut bsel = mi("basalt:qwen4-nvfp4", "qwen4-nvfp4", "Basalt · 128K", false, false, 131072);
            let c = |k: &str, l: &str| Choice { key: k.into(), label: l.into() };
            bsel.basalt = BasaltInfo { on: true, compact: true, other_kv: "".into(), drafter: "".into(),
                drafters: ModelRc::new(VecModel::from(vec![c("", "Automatic"), c("dmtp", "Both"), c("dflash2", "DFlash 2"), c("mtp", "MTP")])) };
            (bsel.senses, bsel.senses_title, bsel.senses_note) = (2, "Pictures".into(), "Off, which saves about 0.8 GB".into());
            (bsel.path, bsel.mem_base, bsel.kv_full, bsel.default_ctx) = (r"D:\Models\Qwen4-35B-A3B-NVFP4.basalt".into(), 21.5, 0.0117, 8192);
            b.set_sel_info(match *data { "bsel" => bsel, "lsel" | "lsel-b" => lsel, "ssel" => services[0].clone(), "dsel" => services[1].clone(), "wsel" => services[3].clone(), "hsel" => services[4].clone(), _ => all[0].clone() });
            b.set_side_left(*data == "lsel" || *data == "models-left");
            ui.set_full(*view == "full");
            b.set_max_h(if *data == "short" { 640.0 } else { 10000.0 });
            b.set_ext_llama(true);
            b.set_ext_basalt(data.starts_with("bsel") || *tab == "extensions");
            b.set_has_basalt(*light);
            b.set_basalt_dir(r"C:\Tools\basalt-v0.12.0-windows-x64".into());
            b.set_basalt_lacks(if *light { basalt::lacks("none".as_ref()).unwrap_or("") } else { "" }.into());
            b.set_ext_gateway(true);
            b.set_ext_services(true);
            b.set_ext_mcp(true);
            b.set_ext_sharing(*data != "nosharing");
            b.set_ext_two(data.starts_with("two") && *data != "two-off");
            b.set_two_paired(!matches!(*data, "two-new" | "two-code"));
            b.set_two_ok(true);
            b.set_two_free(true);
            b.set_two_name("LIVING-ROOM".into());
            b.set_two_line("Free".into());
            b.set_two_detail("NVIDIA GeForce RTX 4070 12 GB · over your network, 1 ms".into());
            b.set_two_models("3 models on both PCs, 2 only there".into());
            b.set_two_code(if *data == "two-code" { "7KQ2-M9XD-0RTV-C4HB" } else { "" }.into());
            b.set_two_code_mins(10);
            b.set_two_addr("192.168.1.20 or my-pc.example.ts.net".into());
            b.set_two_msg(if *data == "two-new" { "The code isn't right, or it's used up: show a new one there" } else { "" }.into());
            b.set_two_guest(if *data == "two-guest" { "Gemma 4 E4B" } else { "" }.into());
            b.set_two_out(if *data == "two-out" { "Gemma 4 E4B for OpenCode" } else { "" }.into());
            b.set_two_use(*data != "two-server");
            b.set_two_turns(*data == "two-server");
            b.set_two_quiet(5);
            b.set_two_send("sooner".into());
            b.set_two_wait(true);
            b.set_two_lan(true);
            b.set_two_lend(*data != "two-client");
            b.set_two_paused(*data == "two-paused");
            b.set_two_share(if *data == "two-server" { "some" } else { "all" }.into());
            b.set_two_share_line(if *data == "two-server" { "3 of 7. New ones stay off" } else { "All, and any you add later" }.into());
            b.set_two_list(ModelRc::new(VecModel::from(["Qwen4 35B", "Gemma 4 E4B", "Muse Glimmer 1.5", "A model with quite a long name of its own Q4_K_M", "Breeze", "Drama 3", "ComfyUI"].iter().enumerate()
                .map(|(i, l)| PinInfo { key: (*l).into(), label: (*l).into(), on: *data != "two-server" || i < 3 }).collect::<Vec<_>>())));
            b.set_two_tailnet(true);
            b.set_ext_folders(true);
            b.set_ext_hotspot(settings.ext("hotspot"));
            let (line, state) = match *data {
                "temp-ask" => ("Downloads PawnIO 2.2.0 (3.4 MB) and its modules (0.1 MB) from GitHub. The driver then starts with Windows, until you uninstall PawnIO.\nWindows asks for administrator approval once, for QwkTray's helper that reads the temperature. It runs only while QwkTray does.", "ask"),
                "temp-on" => ("Read through PawnIO. Add CPU temp to the panel in Panel.", "here"),
                _ => ("Read the processor's temperature with no other program open. Needs PawnIO, a small signed driver.", "none"),
            };
            b.set_ext_cputemp(state == "here");
            b.set_cputemp_line(line.into());
            b.set_cputemp_state(state.into());
            b.set_cputemp_plain(state != "ask");
            b.set_card_gb(12.0);
            let jan = r"C:\Users\you\AppData\Roaming\Jan\data\llamacpp\models";
            b.set_model_folders(ModelRc::new(VecModel::from(vec![PackInfo {
                file: jan.into(), id: jan.into(), label: "Jan".into(), detail: format!("4 models · {jan}").into(), on: true, error: "".into(), image: 0,
            }])));
            b.set_jan_dir("".into());
            b.set_packs_dir(r"C:\Users\you\Qwen Launcher\extensions".into());
            let row = |addon: &str, key: &str, title: &str, body: &str, on: bool| AddonRow { addon: addon.into(), key: key.into(), title: title.into(), body: body.into(), on, ..Default::default() };
            b.set_addon_rows(ModelRc::new(VecModel::from(vec![
                row("notes", "", "Notes 1.0", "Keeps notes on what ran when", true),
                AddonRow { link: "http://my-pc.example.ts.net:7900".into(), ..row("notes", "share", "Open the notes from my devices", "Your Tailscale devices only", true) },
                AddonRow { asks: true, ..row("lights", "", "Lights", r"Turn it on? It runs lights.exe as you, from C:\Users\you\QwkTray\addons\lights: like any program you start, it can read your files and use the network. Only turn on add-ons you trust.", true) },
                AddonRow { broken: true, ..row("old", "", "old", "addon.json doesn't say what to run (\"run\").", false) },
            ])));
            let pk = |id: &str, label: &str, detail: &str, on: bool, error: &str| PackInfo { file: format!("{id}.json").into(), id: id.into(), label: label.into(), detail: detail.into(), on, error: error.into(), image: match id { "comfyui" => 2, "swarmui" => 1, _ => 0 } };
            b.set_packs(ModelRc::new(VecModel::from(vec![
                pk("breeze", "Breeze", "Fast English and Mandarin speech (Breeze-TTS-2.cpp)", true, ""),
                pk("swarmui", "SwarmUI", "SwarmUI, at port 7801", true, ""),
                pk("comfyui", "ComfyUI", "Images from ComfyUI workflows (Comfy Desktop's install)", true, ""),
                pk("drama-3", "Drama 3", "Expressive multi-speaker speech (Fish Audio Drama 3, audio.cpp)", false, ""),
                pk("old", "old.json", "", true, "not a valid pack: expected value at line 1 column 3"),
            ])));
            b.set_view(if *view == "settings" || *view == "full" { "settings".into() } else { "main".into() });
            let mini_snap = *view == "mini";
            b.set_tab((*tab).into());
            b.set_qtab(data.strip_prefix("q-").map(|t| t.split('-').next().unwrap_or(t)).unwrap_or("start").into());
            let page = data.strip_prefix("q-models-").filter(|p| ["switch", "default", "services", "contexts", "model"].contains(p)).unwrap_or(if *data == "q-models-left" { "services" } else { "" });
            b.set_quick_left(*data == "q-models-left");
            b.set_qpage(page.into());
            b.set_qback("".into());
            if page == "model" {
                b.set_model_sel("llama:qwen4-q4km".into());
                b.set_sel_info(ModelInfo { layers: 41, moe_layers: 30, moe_suggest: 28, ..all[2].clone() });
            }
            b.set_cur_info(if *data == "q-models-none" { ModelInfo::default() } else { ModelInfo { restart: *data == "q-models", ..all[0].clone() } });
            // a long list: the panel stops growing, and scrolls
            if matches!(page, "switch" | "contexts") {
                let many = (0..18).map(|i| mi(&format!("llama:m{i}"), &format!("Model {i} with a name of its own"), "llama.cpp", false, true, 32768));
                b.set_models(ModelRc::new(VecModel::from(all.iter().filter(|m| !m.hidden).cloned().chain(many).collect::<Vec<_>>())));
            }
            b.set_ctx_edit(if *data == "q-models-edit" { PRESET.into() } else { "".into() });
            b.set_ctx_restart(*data == "q-models");
            b.set_opt_icon_style(if *tab == "icon" && *light { "pie".into() } else { "color".into() });
            b.set_menu_open(*view == "menu");
            ui.set_open_in(*data == "btn" || *data == "openin");
            for _ in 0..3 {
                now.set(now.get() + Duration::from_millis(700));
                slint::platform::update_timers_and_animations();
            }
            let pw = |ui: &PanelWindow| (ui.get_preferred_w() * scale).round() as u32;
            let _ = mini_snap;
            let mut pw_now = pw(&ui).max(1);
            let mut ph = 0;
            for _ in 0..3 {
                // a layout pass instantiates the new state's elements; measure again after it
                let mut probe = vec![slint::Rgb8Pixel::default(); (pw_now * ph.max(1)) as usize];
                window.set_size(slint::PhysicalSize::new(pw_now, ph.max(1)));
                window.request_redraw();
                window.draw_if_needed(|r| { r.render(&mut probe, pw_now as usize); });
                ph = (ui.get_preferred_h() * scale).round() as u32;
                pw_now = pw(&ui).max(1);
            }
            let pw = pw_now;
            // a model's whole page
            let ph = if *view == "full" && *tab == "get" { 2000 } else { ph };
            window.set_size(slint::PhysicalSize::new(pw, ph));
            now.set(now.get() + Duration::from_millis(700));
            slint::platform::update_timers_and_animations();
            let mut buf = vec![slint::Rgb8Pixel::default(); (pw * ph) as usize];
            // what's further down on the page: scrolled there
            if *view == "full" && (data.starts_with("two") || *data == "lsel-b" || (*data == "bsel" && *light)) {
                let position = slint::LogicalPosition::new(if *data == "lsel-b" { 900.0 } else { 450.0 }, 400.0);
                window.dispatch_event(slint::platform::WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: -560.0 });
                now.set(now.get() + Duration::from_millis(700));
                slint::platform::update_timers_and_animations();
            }
            window.request_redraw();
            window.draw_if_needed(|r| {
                r.render(&mut buf, pw as usize);
            });
            let name = format!("{status}-{view}{}{}-{data}.png", if tab.is_empty() { "" } else { "-" }, tab).replace(".png", if *light { "-light.png" } else { ".png" });
            let file = std::fs::File::create(dir.join(&name)).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), pw, ph);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let bytes: Vec<u8> = buf.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
            enc.write_header().unwrap().write_image_data(&bytes).unwrap();
            println!("{name} {pw}x{ph}");
            if *view == "full" && *data == "lsel" {
                use slint::platform::{PointerEventButton, WindowEvent};
                // the context slider: found by its knob's row, dragged from its left end to its middle, and let go
                let picked: Rc<std::cell::RefCell<Vec<String>>> = Rc::default();
                let p2 = picked.clone();
                b.on_choose(move |k, v| p2.borrow_mut().push(format!("{k} {v}")));
                let at = |x: f32, y: f32| slint::LogicalPosition::new(x, y);
                let tick = || {
                    now.set(now.get() + Duration::from_millis(50));
                    slint::platform::update_timers_and_animations();
                };
                let mut found = None;
                for y in (200..500).step_by(8) {
                    let y = y as f32;
                    window.dispatch_event(WindowEvent::PointerPressed { position: at(748.0, y), button: PointerEventButton::Left });
                    window.dispatch_event(WindowEvent::PointerMoved { position: at(870.0, y) });
                    tick();
                    window.dispatch_event(WindowEvent::PointerReleased { position: at(870.0, y), button: PointerEventButton::Left });
                    tick();
                    if let Some(c) = picked.borrow_mut().drain(..).find_map(|c| c.strip_prefix("model-ctx llama:qwen4-q4km|").map(|v| v.to_string())) {
                        found = Some((y, c));
                        break;
                    }
                }
                let ok = found.as_ref().is_some_and(|(_, c)| c.parse::<u32>().is_ok_and(|c| (16_384..=65_536).contains(&c) && ctxscale::stops(262_144).contains(&c)));
                println!("slider-test: {} dragging the context slider to its middle: {found:?}", if ok { "ok  " } else { "FAIL" });
                window.dispatch_event(WindowEvent::PointerExited);
                b.on_choose(|_, _| ());
            }
            if *view == "full" && *data == "msel" {
                use slint::platform::{PointerEventButton, WindowEvent};
                // New profile: a name and Enter, a name and Create, and Cancel
                let picked: Rc<std::cell::RefCell<Vec<String>>> = Rc::default();
                let p2 = picked.clone();
                b.on_choose(move |k, v| p2.borrow_mut().push(format!("{k} {v}")));
                let tick = || {
                    now.set(now.get() + Duration::from_millis(100));
                    slint::platform::update_timers_and_animations();
                    window.draw_if_needed(|r| { r.render(&mut vec![slint::Rgb8Pixel::default(); (pw * ph) as usize], pw as usize); });
                };
                let click = |x: f32, y: f32| {
                    let position = slint::LogicalPosition::new(x, y);
                    window.dispatch_event(WindowEvent::PointerMoved { position });
                    window.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
                    window.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
                    tick();
                };
                let key = |t: slint::SharedString| {
                    window.dispatch_event(WindowEvent::KeyPressed { text: t.clone() });
                    window.dispatch_event(WindowEvent::KeyReleased { text: t });
                    tick();
                };
                for (how, x) in [("Enter", 0.0), ("Create", 901.0), ("Cancel", 965.0), ("Create without a name", 901.0)] {
                    picked.borrow_mut().clear();
                    click(916.0, 528.0);
                    let asked = b.get_naming() == PRESET;
                    if how != "Create without a name" {
                        "fast".chars().for_each(|c| key(c.to_string().into()));
                    }
                    if x == 0.0 { key(slint::platform::Key::Return.into()) } else { click(x, 554.0) }
                    let want = if matches!(how, "Enter" | "Create") { vec![format!("setup-save {PRESET}|fast")] } else { vec![] };
                    let ok = asked && *picked.borrow() == want && b.get_naming().is_empty() == (how != "Create without a name");
                    println!("click-test: {} New profile, {how}: {}", if ok { "ok    " } else { "FAIL  " }, picked.borrow().join(", "));
                }
                b.set_naming("".into());
                b.on_choose(|_, _| {});
            }
            if *data == "hold" {
                use slint::platform::{PointerEventButton, WindowEvent};
                // open the gateway's Privacy line and look inside
                let at = slint::LogicalPosition::new(320.0 / window.scale_factor(), 627.0 / window.scale_factor());
                window.dispatch_event(WindowEvent::PointerMoved { position: at });
                window.dispatch_event(WindowEvent::PointerPressed { position: at, button: PointerEventButton::Left });
                window.dispatch_event(WindowEvent::PointerReleased { position: at, button: PointerEventButton::Left });
                window.dispatch_event(WindowEvent::PointerExited);
                now.set(now.get() + Duration::from_millis(700));
                slint::platform::update_timers_and_animations();
                picture(&window, &dir.join("privacy-open.png"));
            }
            if *tab == "get" {
                use slint::platform::{PointerEventButton, WindowEvent};
                if *data == "first" {
                    // the first row's Get
                    let picked: Rc<std::cell::RefCell<Vec<String>>> = Rc::default();
                    let p2 = picked.clone();
                    b.on_choose(move |k, v| p2.borrow_mut().push(format!("{k} {v}")));
                    let position = slint::LogicalPosition::new(661.0, 189.0);
                    window.dispatch_event(WindowEvent::PointerMoved { position });
                    window.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
                    window.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
                    let ok = *picked.borrow() == ["get-start gemma-4-E2B-it-Q4_K_M"];
                    println!("click-test: {} Get starts that model {}", if ok { "ok  " } else { "FAIL" }, picked.borrow().join(", "));
                    b.on_choose(|_, _| {});
                }
                let position = slint::LogicalPosition::new(450.0, 400.0);
                window.dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: -3000.0 });
                now.set(now.get() + Duration::from_millis(700));
                slint::platform::update_timers_and_animations();
                picture(&window, &dir.join(format!("get-{data}-end.png")));
                window.dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: 3000.0 });
                window.dispatch_event(WindowEvent::PointerExited);
            }
            if *data == "q-models-switch" {
                // the list goes to its end while the top stays
                let position = slint::LogicalPosition::new(500.0, 400.0);
                window.dispatch_event(slint::platform::WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: -3000.0 });
                now.set(now.get() + Duration::from_millis(700));
                slint::platform::update_timers_and_animations();
                picture(&window, &dir.join("quick-switch-end.png"));
                window.dispatch_event(slint::platform::WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: 3000.0 });
                window.dispatch_event(slint::platform::WindowEvent::PointerExited);
            }
            if *data == "q-models" {
                click_test(&ui, &window, &now);
            }
            if *view == "full" && *tab == "panel" && *data == "ready" {
                drag_test(&ui, &window, &now, settings, &edit_blocks, &dir);
            }
            if *data == "models" {
                hover_test(&ui, &window, &now);
            }
        }
        // tray icon styles at 64 px, for a look
        for (style, st, f) in [(icons::Style::Color, "ready", 0.9), (icons::Style::Color, "idle", 0.1), (icons::Style::Color, "busy", 0.5), (icons::Style::Color, "down", 0.0),
                               (icons::Style::Pie, "ready", 0.33), (icons::Style::Pie, "ready", 0.66), (icons::Style::Pie, "idle", 0.95), (icons::Style::Pie, "down", 0.1)] {
            let (px, rgba) = icons::draw(style, st, f, 64);
            let file = std::fs::File::create(dir.join(format!("icon-{style:?}-{st}-{}.png", (f * 100.0) as i32))).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), px as u32, px as u32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&rgba).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::PanelItem;

    #[test]
    fn unchanged_rows_stay_unchanged_between_refreshes() {
        let choices = || ModelRc::new(VecModel::from(ctx_choices(65536, 32768, |_| Some(1.0))));
        let row = || ModelInfo { name: "llama:x".into(), ctx_choices: choices(), ..Default::default() };
        let model = VecModel::from(vec![row()]);
        let mut fresh = vec![row()];
        // the cause: the same choices in a new list count as a changed row
        assert!(model.row_data(0).as_ref() != Some(&fresh[0]));
        keep_lists(&model, &mut fresh);
        assert!(model.row_data(0).as_ref() == Some(&fresh[0]), "same contents: the row is left alone");
        // a real change still comes through
        let mut changed = vec![ModelInfo { name: "llama:x".into(), ctx_choices: ModelRc::new(VecModel::from(ctx_choices(131072, 32768, |_| None))), ..Default::default() }];
        keep_lists(&model, &mut changed);
        assert!(model.row_data(0).as_ref() != Some(&changed[0]));
    }

    #[test]
    fn what_opens_beside_the_panel_leaves_the_panel_where_it_is() {
        // a screen from 60 to 2560, a panel 425 wide, 400 beside it
        let at = |x, side| with_side(x, 425, side, (60, 2560));
        assert_eq!(at(75, (0, false)), (75, 0), "nothing open");
        assert_eq!(at(75, (400, false)), (75, 0), "at its right: the window only gets wider");
        assert_eq!(at(2120, (400, true)), (1720, 400), "at its left: the window starts that much sooner");
        assert_eq!(at(2000, (400, false)), (1735, 0), "no room at the right and none asked for at the left: moved in");
        assert_eq!(at(100, (400, true)).0, 60, "never past the screen's edge");
    }

    #[test]
    fn typed_context_sizes() {
        assert_eq!(parse_ctx("40K"), Some(40960));
        assert_eq!(parse_ctx(" 40 k "), Some(40960));
        assert_eq!(parse_ctx("1M"), Some(1048576));
        assert_eq!(parse_ctx("0.5m"), Some(524288));
        assert_eq!(parse_ctx("100,000"), Some(100000));
        assert_eq!(parse_ctx("40"), Some(40960), "a small bare number means thousands");
        assert_eq!(parse_ctx("abc"), None);
        assert_eq!(parse_ctx("0"), None);
        assert_eq!(ctx_label(1048576), "1M");
        assert_eq!(ctx_label(24576), "24K");
    }

    #[test]
    fn context_choices_stop_at_what_the_model_was_trained_for() {
        let keys = |v: Vec<Choice>| v.iter().map(|c| c.key.to_string()).collect::<Vec<_>>();
        assert_eq!(keys(ctx_choices(65536, 32768, |_| None)), ["8192", "16384", "24576", "32768", "49152", "65536", "custom"]);
        let big = ctx_choices(1048576, 40960, |c| Some(c as f64 / 1e5));
        assert!(keys(big.clone()).contains(&"1048576".to_string()) && keys(big.clone()).contains(&"40960".to_string()));
        assert_eq!(big[0].label, "8K · ~0.1 GB");
        // unknown limit: up to 128K
        assert_eq!(keys(ctx_choices(0, 0, |_| None)).len(), 8);
    }

    #[test]
    fn model_menu_folders_keep_order_and_mark_the_model_in_use() {
        let m = |name: &str, group: &str| ModelInfo { name: name.into(), label: name.into(), group: group.into(), ..Default::default() };
        let mut s = Settings::default();
        let mut sorted = |by: &str| {
            s.model_sort = by.into();
            let mut v = vec![ModelInfo { mem_base: 9.0, ctx: 8192, ..m("beta", "") }, ModelInfo { default_ctx: 65536, ..m("Alpha", "") }, ModelInfo { mem_base: 20.0, ctx: 32768, ..m("gamma", "") }];
            sort_models(&mut v, &s);
            v.iter().map(|m| m.name.to_string()).collect::<Vec<_>>().join(" ")
        };
        for (by, order) in [("", "beta Alpha gamma"), ("name", "Alpha beta gamma"), ("-name", "gamma beta Alpha"), ("context", "Alpha gamma beta"), ("size", "gamma beta Alpha"), ("-size", "beta gamma Alpha"), ("speed", "beta Alpha gamma")] {
            assert_eq!(sorted(by), order, "{by}: what isn't known goes last");
        }
        let rows = vec![m("qwen4-35b", "Strata"), m("qwen4-strata", "Strata"), m("llama:nemotron", "llama.cpp"), m("llama:e2b", "Jan"),
                        m("llama:12b", "Jan"), m("llama:muse", "Coding")];
        let homes: Vec<String> = ["Strata", "llama.cpp", "Jan"].map(String::from).to_vec();
        let names = |g: &[FolderInfo]| g.iter().map(|f| f.name.to_string()).collect::<Vec<_>>();
        // no order of the user's: as the models come
        let (g, cur) = model_groups(&rows, "llama:muse", &[], &homes);
        assert_eq!(names(&g), ["Strata", "llama.cpp", "Jan", "Coding"]);
        assert_eq!(cur, "Coding");
        assert_eq!(g[3].label, "1 model · llama:muse in use");
        assert!(g[3].current && g[3].custom && !g[0].custom);
        assert_eq!(g[2].label, "2 models");
        // the user's order, with an empty folder of theirs kept and an emptied usual one dropped
        let order: Vec<String> = ["Coding", "Empty one", "Jan"].map(String::from).to_vec();
        let moved: Vec<ModelInfo> = rows.iter().cloned().map(|mut r| { if r.group == "llama.cpp" { r.group = "Coding".into(); } r }).collect();
        let (g, _) = model_groups(&moved, "qwen4-35b", &order, &homes);
        assert_eq!(names(&g), ["Coding", "Empty one", "Jan", "Strata"]);
        assert_eq!(g[1].label, "empty");
        assert_eq!(g[0].label, "2 models");
    }

    fn keys(s: &Settings, bar: bool) -> Vec<&str> {
        s.items.iter().filter(|i| i.bar == bar).map(|i| i.key.as_str()).collect()
    }

    #[test]
    fn panel_items_stay_within_the_caps() {
        let mut s = Settings::default();
        // 3 bars and 4 numbers, whatever the defaults are
        s.items = ["vram", "ram", "context"].iter().map(|k| PanelItem::new(k, true))
            .chain(["speed", "temp", "cache", "last"].iter().map(|k| PanelItem::new(k, false)))
            .collect();
        assert_eq!(keys(&s, true), ["vram", "ram", "context"]);
        // a 4th bar fits beside the big one, a 5th doesn't
        edit_items(&mut s, "add", "gpu");
        assert_eq!(keys(&s, true), ["vram", "ram", "context"], "GPU load starts as a number");
        edit_items(&mut s, "bar", "gpu");
        edit_items(&mut s, "bar", "cache");
        assert_eq!(keys(&s, true), ["vram", "ram", "context", "gpu"]);
        // "up to 3 bars": the last bar becomes a number
        edit_items(&mut s, "x", "");
        s.bar_style = "bars".into();
        s.fit_caps();
        assert_eq!(keys(&s, true), ["vram", "ram", "context"]);
        assert!(keys(&s, false).contains(&"gpu"));
        // numbers stop at 6
        for k in ["requests", "uptime", "temp", "speed"] {
            edit_items(&mut s, "add", k);
        }
        assert!(keys(&s, false).len() <= config::MAX_NUMBERS);
        // order moves within its own group only
        edit_items(&mut s, "down", "vram");
        assert_eq!(keys(&s, true), ["ram", "vram", "context"]);
        edit_items(&mut s, "up", "ram");
        assert_eq!(keys(&s, true), ["ram", "vram", "context"]);
        // speed can't be a bar
        edit_items(&mut s, "num", "context");
        edit_items(&mut s, "bar", "speed");
        assert!(!keys(&s, true).contains(&"speed"));
    }

    #[test]
    fn gpu_hotspot_module_gates_its_item() {
        let mut s = Settings::default();
        s.items = vec![];
        s.mini_stats = vec![];
        assert!(!s.ext("hotspot"));
        edit_items(&mut s, "add", "hotspot");
        assert!(s.items.is_empty(), "the module is off: its item can't be added");
        s.set_ext("hotspot", true);
        edit_items(&mut s, "add", "hotspot");
        assert_eq!(s.items, vec![PanelItem::new("hotspot", false)]);
        assert_eq!(config::kind("hotspot").unwrap().label, "GPU hotspot");
        assert!(s.shows("hotspot"));
    }

    #[test]
    fn gpu_hotspot_module_off_keeps_its_settings_without_taking_slots() {
        let mut s = Settings::default();
        s.items = vec![];
        s.mini_stats = vec![];
        s.set_ext("hotspot", true);
        edit_items(&mut s, "add", "hotspot");
        s.mini_stats = vec!["hotspot".into(), "status".into()];
        s.set_ext("hotspot", false);
        // hidden while off, but kept for when it's turned back on
        s.mini_stats.push("ram".into()); // room for a second shown reading
        s.fit_caps();
        assert_eq!(s.mini_stats, ["hotspot", "status", "ram"]);
        assert!(s.items.iter().any(|i| i.key == "hotspot"));
        // back on: the kept reading returns, and the widget still shows at most two
        s.set_ext("hotspot", true);
        s.fit_caps();
        assert_eq!(s.mini_stats, ["hotspot", "status"]);
    }

    #[test]
    fn old_settings_files_still_load() {
        let dir = std::env::temp_dir().join("qwen-tray-test");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("s.json");
        std::fs::write(&f, r#"{"pins":["vram","speed","temp","ram"],"notifications":false}"#).unwrap();
        let s = Settings::load(&f);
        assert_eq!(s.items, vec![PanelItem::new("vram", true), PanelItem::new("speed", false), PanelItem::new("temp", false), PanelItem::new("ram", true), PanelItem::new("last", false)]);
        assert!(!std::fs::read_to_string(&f).unwrap().contains("pins"), "rewritten in the new form");
        assert!(!s.notifications);
        assert!(!s.ext("hotspot"), "a new optional module starts off for existing setups");
    }
}

/// The developer's own measurements and file paths, kept outside the source: `data/measurements.json` in the folder
/// QWEN_TRAY_DEV names. The live tests (`cargo test -- --ignored --nocapture`) do nothing without it.
#[cfg(test)]
pub fn dev_data() -> Option<serde_json::Value> {
    let Some(dir) = std::env::var_os("QWEN_TRAY_DEV") else {
        println!("QWEN_TRAY_DEV isn't set: nothing to check against");
        return None;
    };
    let text = std::fs::read_to_string(PathBuf::from(dir).join("data").join("measurements.json")).expect("data/measurements.json");
    Some(serde_json::from_str(&text).expect("valid JSON"))
}

#[cfg(test)]
mod live {
    use super::*;

    fn settings(data: &serde_json::Value) -> Settings {
        Settings::load(std::path::Path::new(data["settings"].as_str().expect("settings path")))
    }

    /// VRAM estimates against what llama-server really used.
    #[test]
    #[ignore]
    fn vram_estimates_vs_measured() {
        let Some(data) = dev_data() else { return };
        let s = settings(&data);
        for c in data["vram"].as_array().into_iter().flatten() {
            let name = c["model"].as_str().unwrap_or("");
            let Some(mut m) = s.llama_models.iter().find(|m| m.name.starts_with(name)).cloned() else { println!("{name}: not set up"); continue };
            m.ctx = c["ctx"].as_u64().map(|v| v as u32).unwrap_or(m.ctx);
            m.gpu_layers = c["gpu_layers"].as_i64().map(|v| v as i32).unwrap_or(m.gpu_layers);
            m.cpu_moe_layers = c["expert_layers_in_ram"].as_u64().map(|v| v as u32).unwrap_or(m.cpu_moe_layers);
            if let Some(args) = c["args"].as_array() {
                m.args = args.iter().filter_map(|x| x.as_str().map(String::from)).collect();
            }
            let (Some(est), Some(gib)) = (llama_vram_at(&m, m.ctx), c["gib"].as_f64()) else { println!("{name}: unreadable"); continue };
            println!("{:<30} est {est:5.2}  measured {gib:5.2}  diff {:+.2}", c["name"].as_str().unwrap_or(name), est - gib);
            assert!((est - gib).abs() < 0.8, "the estimate is off by more than it should be");
        }
    }

    /// The Models tab's context choices for the real models.
    #[test]
    #[ignore]
    fn context_choices() {
        let Some(data) = dev_data() else { return };
        let line = |c: Vec<Choice>| c.iter().map(|c| c.label.to_string()).collect::<Vec<_>>().join(" | ");
        for p in data["strata_presets"].as_array().into_iter().flatten().filter_map(|p| p.as_str()) {
            let max = strata_model(p).and_then(|(f, _)| gguf::layout_cached(&f)).map(|l| l.max_ctx).unwrap_or(0);
            println!("{p} (cache): {}", line(ctx_choices(max, 65536, |c| strata_cache_gb(p, c))));
            println!("  cost: {} | need: {}", strata_cost(p, 65536).unwrap_or_default(), strata_need(p, 65536).map(need_text).unwrap_or_default());
        }
        for m in &settings(&data).llama_models {
            let max = gguf::layout_cached(&m.gguf).map(|l| l.max_ctx).unwrap_or(0);
            println!("{} (VRAM): {}", m.name, line(ctx_choices(max, m.ctx, |c| llama_vram_at(m, c))));
            println!("  cost: {} | need: {}", llama_cost(m, m.ctx).unwrap_or_default(), llama_need(m).map(need_text).unwrap_or_default());
        }
    }
}
