# How QwkTray works

QwkTray is one program for Windows and Linux (Rust, with a Slint interface). This page describes it on Windows; [linux.md](linux.md#how-the-code-is-split) says how the Linux version is split off. It shows a tray icon and panel, starts and stops model servers, and runs a local HTTP gateway that other apps call. The models run in separate programs. The tray only manages them and passes requests to them.

This page is for people changing the code. To build and test, see [building.md](building.md). For the HTTP API, see [gateway.md](gateway.md).

## Processes, ports and the request path

```
apps ──HTTP──> gateway (inside QwkTray.exe) ──HTTP──> model servers on 127.0.0.1
               127.0.0.1 and ::1 :8090                  Strata            :8080
               also :11434 (Ollama's port)              llama-server      per model (default 8081)
                                                        Basalt            per model (default 8110)
                                                        breeze-server     :8092
paired PC <──encrypted, :8097──> QwkTray.exe            audiocpp_server   :8094
                                                        ComfyUI           :8188
QwkTray.exe --mcp  (started by Claude; a client of the gateway)
QwkTemp.exe        (optional Windows service; reads CPU temperature)
SwarmUI, OpenAI-compatible image apps: at the port the user gives
```

The ports are defaults from `Settings::default`, `LlamaModel::default`, `BasaltModel::default`, `default_services` and `image_apps::KINDS`.

- The gateway, the panel and the tray icon are one process. There is no separate server process.
- The gateway is an extension that the user can turn off. A fresh install starts with it on and every other extension off.
- `QwkTray.exe --mcp` is a second copy that speaks MCP over stdin and stdout (`mcp::run`). It starts the tray if the gateway does not answer.
- `QwkTemp.exe` runs as a service so that the tray never needs administrator rights. It writes one number to shared memory (`temp_link.rs`).
- A second normal launch of `QwkTray.exe` sends its command (such as `--stop` or `--panel`) to the running one and exits (`win::single_instance`, `tray::send_to_running`).
- Settings (`tray-settings.json`), `logs`, `extensions` (model packs) and `addons` live beside the exe (`Paths::discover`).

## Threads and what each owns

| Thread | Started by | Owns |
|---|---|---|
| UI thread (Slint event loop) | `main` | `App` (all panel state), the windows, the tray icon and its hidden message window, Slint timers |
| Poller | `start_polling` | Readings: server health and metrics, GPU counters, RAM, CPU, temperatures. Every 1 s while something is visible or busy, else 3 s |
| Operation threads | `begin` | One start, stop, load, unload, restart or switch of the text model |
| Gateway listeners | `gateway::listen`, `Hub::set_ollama` | Accepting connections |
| Connection threads | the listeners | One request each (`handle`) |
| Gateway tick | `tick_loop` | Every 15 s: expired leases and sessions, idle unloads, the default and kept models |
| Service poller | `gateway::start` | Every 3 s: which voice and image servers have a model loaded or are busy |
| Multi-device sharing | `partner::run` | Pairing, listening for the other PC, asking how it is |

There are also short-lived helpers: downloads (`get_ui.rs`), speed tests, sharing changes, add-ons (`addons.rs`) and file checks (`files.rs`).

`App` sits in a thread-local named `APP`. Only the UI thread touches it, through `app(|a| ...)`. Other threads post closures with `later(|a| ...)`, which uses `slint::invoke_from_event_loop`.

`Hub` is the gateway's shared state. It is created once, on first use (`gateway::start`, a `OnceLock` read with `gateway::hub()`). If the gateway was never turned on, `hub()` is `None`.

## How the UI is updated

`refresh(a)` is the one place that pushes state to the screen. It reads `App`, builds the readings with `monitor::build`, and sets properties on the Slint global `Bridge` (`ui/app.slint`). It runs after every poll and after most actions.

The full settings window and the model list window are separate windows with their own `Bridge`. `build.rs` generates `mirror()`, which copies every `in property` of `Bridge` to them. Properties that are not `in property`, and the few listed in `OWN` in `build.rs`, are not copied.

List models are updated in place (`sync`, `keep_lists`), so hover states and open dropdowns survive a refresh.

Input goes the other way through `Bridge` callbacks wired in `wire_bridge`: `action(name)`, `toggle(name, on)` and `choose(kind, value)`. They call the `main.rs` functions of the same names.

## How the gateway and UI threads talk

The two sides meet in `Hub` and in two directions of messages.

- **UI to gateway.** `push_gateway` copies settings, the GPU reading and a `TextState` (current text model, port, health, busy, context, all text models with memory estimates) into `Hub`.
- **Gateway to UI.** Only the UI thread may start or switch the text model. The gateway sends a `TextCmd` (`Start`, `Switch`, `Unload`, `Context`) through the closure given to `gateway::start`. That closure calls `later`, and `text_cmd` carries it out. The connection thread then polls `TextState` until the change shows (`wait_for`).
- **Voice and image servers** are run by the gateway threads directly, through `services.rs`.
- **The panel asking the gateway** to load or unload uses `Hub::load_in_background` and `Hub::unload_in_background`, which spawn threads.

## Locks and rules that prevent freezes

- **The window's thread must not wait.** `later` logs "the window stood still" when a closure takes 200 ms or more.
- **Do not ask the disk on every refresh.** `files.rs` returns the last answer at once and rechecks old ones on another thread.
- **Do not ask servers that may be down more than needed.** A refused connection takes about a second on Windows. Lists use `state_recent` (the service poller's answer). Decisions use `units()`, which asks each server now.
- **`app()` never nests.** Every entry point is queued on the event loop.
- **One load or unload decision at a time:** the `gpu` mutex. CPU models use the `cpu` mutex, so they never wait for the GPU.
- **Waiting for a turn holds no GPU lock,** so other requests can go meanwhile (`acquire`, `take_turn`).
- **The tick and the speed test only `try_lock` the GPU.** They skip or fail instead of waiting.
- **Poisoned mutexes are recovered** by the helper `lock()`.
- **Sockets are kept out of child processes** (`sys::keep_private`, `sys::clone_private`). Otherwise a server started for a request keeps the connection open and the app never sees it close.

## The life of one chat request

`POST /v1/chat/completions`:

1. `listen` accepts the connection and spawns a thread that runs `handle`.
2. `read_request_with` reads it. `usual_address` fixes a missing or doubled `/v1`.
3. `handle` refuses a foreign `Host` (`host_ok`) and websites (`origin_ok`), and answers browser preflights.
4. `who` names the app: the `X-App` header, else the program at the other end of the connection.
5. `route` tries `ollama::route` first, then matches the path.
6. A model that only the paired PC has goes there (`only_there`, `partner::there_only`).
7. `resolve_text` picks the model. An unknown name means the current one.
8. `partner::try_there` sends it to the other PC if that would be clearly sooner.
9. `Hub::acquire` makes the model available and returns a `Guard`:
   - `join`: already loaded and fine as it is, so count it and go.
   - `take_turn`: wait while another app's models would be pushed out (rules in `turns.rs`).
   - Take the `gpu` mutex and try `join` again.
   - `plan` (which calls `residency::plan`) lists what must go; `unload_now` removes each after its requests finish (`wait_idle`, up to 10 minutes).
   - `load_now`, or `start_with` first for another context. For a text model this calls `ensure_text`, which sends `TextCmd::Switch` or `Start` and waits.
10. `proxy` and `proxy_over` forward the request and stream the answer back.
11. Dropping the `Guard` calls `release`, which updates use counts and times.
12. `handle` logs one line: method, path, model, status, time and app. Never the content.

Strata may load the model only when the request reaches it. llama.cpp and Basalt load while their server starts.

Speech and speech to text follow the same path, plus `Hub::line`, because their servers take one request at a time.

## Switching the text model

The user or the gateway calls `switch_model`. It points `Paths` at the new model (`use_model`), saves the choice, and if a server is up runs `begin(Op::Switch)`: stop the old one, start the new one, on a thread. `finish` then records the result on the UI thread.

A Strata model is a launch preset, run with the `strata` command (`strata::run`). A llama.cpp model has the id `llama:<name>` (`LLAMA_PREFIX`) and runs as `llama-server` (`llama.rs`). llama.cpp has no "unloaded but running" state: unload ends the process.

A Basalt model has the id `basalt:<name>` (`BASALT_PREFIX`). `basalt.rs` writes `logs\basalt-<name>.json` and runs `basalt.exe serve --config` with it. That starts a Python server, which starts the engine, so stopping ends the whole process tree. Unload ends it too: that frees its RAM as well, and Basalt plans its memory with what is free when it starts. For the same reason `start` first waits until the last model's memory is back. Basalt answers only to the name it was started with, so the gateway puts that name into the request (`Request::naming`).

`engine.rs` holds what the engines have in common. `Engine::ends` says whether unloading ends the server.

## Taking turns on the GPU

- The loaded model never makes anyone wait.
- A request that would push out a model another app is using, or used within the hold time, waits. An app never waits for itself.
- A session (`POST /x/session`) keeps an app's models between its requests. A lease (`POST /x/lease`) holds a model as if a request were running.
- Unless "one app at a time" is on, a waiting app gets in after twice the hold time, at least 60 s. With no hold time it does not wait for other requests' hold at all. Sessions still count.
- First come, first served among those that may go (`turns::may_go`). The user can let one in (`let_in`).
- What fits together is decided by `residency.rs`: policies `Auto`, `Keep`, `Manual`, and "large" models that take the whole GPU. CPU models are outside these rules.

## Unloading when idle

Three places do this:

- **Strata text models:** Strata does it. The tray passes `idle-unload` when it starts it (`begin`).
- **llama.cpp and Basalt text models:** `own_idle` in `main.rs`, on each poll.
- **Voice and image models with the Auto policy:** `tick_loop`. It also closes image apps that the tray started and that nothing used for a while, unless someone's page of it is open (`keep_open`).

The default text model is not unloaded for being idle while it's set to stay loaded (`Settings::stays`). `idle_min_of` has the minutes for each model.

## The default model coming back

A text model with the `keep` policy is the default (`Settings::is_default`). Other models may push it out. `tick_loop` calls `bring_back`, and `may_come_back` allows it only when:

- no other GPU model was used for `default_back_min` minutes (`residency::default_back`);
- nobody is queued and no session is open;
- no full-screen program runs, and other programs left enough VRAM;
- it is not parked. It is parked when the user presses Stop or Unload (`by_hand`, `park`) or when it failed to load. Asking for a text model ends that.

What it comes back to is `Settings::rest`: `Ready`, `Standby` or `Offline`. For the last two, `bring_back` sends `TextCmd::Rest` on each check until it's there, and `rest_text` in `main.rs` does one step each time: stop what runs, pick the model, start its server without the model. A step that failed parks it. `stand_by` starts that server in the background, since Strata may check its files or update itself first, and other models can load meanwhile. When another engine takes over, a default model on standby keeps its Strata server (`keep_up` in `begin`); `strata_start` stops it when another preset needs the port.

## Context asked for by an app

`/x/load` with `ctx` wants that size. Ollama's `num_ctx` asks for at least that size (`ctx_at_least`, `Ask::at_least`).

`ctx_allowed` checks the "apps can change context" setting, the model's maximum and the memory estimate. `acquire` then sees through `ctx_wanted` that the server must start again, and `start_with` sends `TextCmd::Context`. `context_for` starts or switches the model with that size and remembers it in `App::app_ctx`. The user's own setting is not changed. When the model is unloaded, `app_ctx_over` returns to it.

## A request sent to the other PC

Multi-device sharing is experimental and off by default. `partner.rs` has both sides; `link.rs` is the encrypted connection (Noise protocol).

- **Asking side:** `try_there` calls `pick`, which wants a matching model there (`twin`) and estimates which PC finishes first (`seconds`, `better`). `go` and `dial` ask the peer to run it, then the request is proxied over that link. If the peer refuses, it runs here.
- **Keep the loaded model** (`two_keep`, `Hub::keeps`): `pick` also says yes when a voice or image model here would evict another one. `more` then lists the other PC's voice and image models that aren't here (`not_here`), and `plan_there` answers `/x/plan` with `on`.
- **Client Only** (`Hub::client`): `client_route` sends every app's request over before the usual routes see it. `place` finds the model there, and `go_or_wait` asks again while the other PC says `later`. `acquire` refuses apps' requests here, and `may_come_back` and `tick_loop` load nothing. With `two_fallback`, `sends_all` is off while the other PC can't be reached.
- **In turn** (`Hub::serves`): `at_work` lets the other PC in whatever runs here, and its request takes a turn in the queue like any app's.
- **Lending side:** `serve` calls `run_for`, which checks the path is in `WORK`, the model is shared, and the card is free (`at_work`, `makes_room`). It then passes the request to its own gateway on 127.0.0.1.

## Source map

| File | What it does |
|---|---|
| `src/main.rs` | `App`, startup, polling, `refresh`, user actions, text model operations, windows, `--probe`, snapshot code, many memory estimates |
| `src/gateway.rs` | `Hub`, HTTP, routes, queue, leases, sessions, loading and unloading, ComfyUI workflows |
| `src/ollama.rs` | Ollama's API (a submodule of `gateway`) |
| `src/partner.rs` | Multi-device sharing (a submodule of `gateway`) |
| `src/link.rs` | Encrypted connection between paired PCs |
| `src/residency.rs` | What may be loaded together |
| `src/turns.rs` | Who waits for whom |
| `src/config.rs` | `Settings`, `Paths`, `Service`, panel item kinds, start with Windows |
| `src/services.rs` | Start, stop, load and unload voice and image servers |
| `src/image_apps.rs` | SwarmUI and OpenAI-compatible image apps |
| `src/packs.rs` | Model pack files in `extensions` |
| `src/engine.rs` | Which program runs a model, and what they have in common |
| `src/llama.rs` | `llama-server` |
| `src/basalt.rs` | Basalt: its config, starting and stopping it, and what a `.basalt` file says |
| `src/strata.rs` | Strata's HTTP API and command line |
| `src/monitor.rs` | Panel readings and alerts |
| `src/sys.rs` | Memory, GPU, CPU and process readings from Windows |
| `src/hotspot.rs` | GPU hotspot temperature through NVIDIA's driver |
| `src/cputemp.rs` | CPU temperature from a helper or monitoring program |
| `src/tempget.rs`, `src/temp_link.rs`, `src/bin/qwktemp.rs` | Getting the CPU temperature helper; what both share; the helper |
| `src/get.rs`, `src/get_ui.rs` | Settings › Installs: downloads and their page |
| `src/net.rs` | HTTPS downloads and SHA-256 |
| `src/gguf.rs` | Reads GGUF headers |
| `src/ctxscale.rs` | The context slider's scale |
| `src/setup.rs` | First-run search for what is installed |
| `src/setups.rs` | Saved setups per model, load times |
| `src/speedtest.rs` | Benchmark with a small context |
| `src/folders.rs` | GGUF models from other folders |
| `src/arrange.rs` | Panel editor layout logic |
| `src/jobs.rs` | Picture progress and cancelling |
| `src/pictures.rs` | Input pictures for ComfyUI |
| `src/share.rs` | Sharing over Tailscale or the local network |
| `src/addons.rs` | Add-on programs ([addons.md](addons.md)) |
| `src/mcp.rs` | The `--mcp` server |
| `src/update.rs` | Signed updates |
| `src/tray.rs`, `src/icons.rs` | Tray icon, menu, balloons; drawn icons |
| `src/win.rs` | Win32 helpers, single instance |
| `src/files.rs` | Cached file checks |
| `src/guide.rs` | Shows [guide.md](guide.md) in the app |
| `src/docs.rs` | Builds the pages in `docs/` into the app; the gateway serves them under `/docs` |
| `ui/app.slint`, `ui/icons/` | All windows and `Bridge` |
| `build.rs` | Compiles the UI, generates `mirror`, adds icon and manifest |
| `tools/`, `installer/`, `tests/release/`, `assets/` | Release scripts, installer, update test data, images |

## How to add a gateway call

1. Add a match arm in `route` (`src/gateway.rs`), above the final `/v1/` and `_` arms. Return `(status, model)`. Answer with `respond` or `error`.
2. If it uses a model, find it with `resolve_known` (404 on unknown names) and call `acquire`. Keep the `Guard` while the work runs.
3. Host and website checks already happen in `handle`.
4. If the paired PC should run it too, add the path to `WORK` in `partner.rs` and call `partner::try_there`.
5. Test it with the `with_tray` and `call` helpers in the tests of `gateway.rs`.
6. Document it in [gateway.md](gateway.md).

## How to add a setting

Follow `apps_ctx`:

1. Add a field to `Settings` and a value in `Settings::default` (`config.rs`). Old files load because the struct uses `serde(default)`.
2. Add `in property <bool> opt-name` to `Bridge` in `ui/app.slint`.
3. Set it in `refresh` (`b.set_opt_name(...)`).
4. In the UI, call `Bridge.toggle("name", v)`.
5. Add the arm to `toggle` in `main.rs`, which saves and refreshes. For values that are not on or off, use `Bridge.choose` and `choose`.
6. The gateway reads it from its copy of `Settings`, which `push_gateway` updates.

An extension switch is named `ext-<key>`; `toggle` handles it generically and calls `apply_extensions`. Read it with `Settings::ext`.

## How to add a settings page row

In `ui/app.slint`, find the page by `Bridge.tab`: `general`, `network` (Connections), `devices` (Multi-device), `get` (Installs), `models`, `panel`, `icon` (Tray), `alerts`, `claude`, `extensions`. Add a row like its neighbors. `SettingRow` takes `title`, `body`, `tip` (shown behind a (?)), `on` and `toggled`. Some options also appear in the panel's quick settings, which is a separate place in the same file. Then wire it as above.

## How to add a panel reading

1. Add an `ItemKind` to `ITEMS` in `config.rs` and raise the array length.
2. Add a match arm in `reading` in `monitor.rs`.
3. If it needs new data, add a field to `Sample`, fill it in `read_sample` or the poller loop in `start_polling`, and give it a value in `monitor::example` (used by previews and snapshots).
4. For the small widget, add it to `MINI_KEYS` in `main.rs`, and add a short label in `monitor::build` if the name is long.
5. To show it on a fresh install, add it to `items` in `Settings::default`.

## How to support another model server

- **Image app:** add its kind to `KINDS` in `image_apps.rs` and handle it in that file's `state`, `models`, `test`, `make`, `free` and `close`. Add it to `BACKENDS` in `packs.rs`. Then search for `image_apps::SWARM` to find the other places (`services.rs`, the model list in `gateway.rs`, `partner.rs`, `main.rs`), and see `Service::untold` in `config.rs`.
- **Voice or speech-to-text server:** add the name to `BACKENDS`, handle it in `services::state`, `args`, `load` and `unload`, and check the speech route in `route`. A model pack then describes each model.
- **Another text server:** add it to `Engine` and `Own` in `engine.rs`, with a prefix for its ids and a list of its models in `Settings`. Then follow `Engine::Basalt` and `BASALT_PREFIX`: `model_rows` and `text_models` in `main.rs`, `info` in `gateway.rs`, `setups.rs`, `speedtest.rs`, and its card and model page in `ui/app.slint`.

## How to add a docs page

Put the file in `docs/`, add it to `PAGES` in `src/docs.rs`, and link it from `docs/README.md`. Tests in that file check the list and the links between pages.

## Design decisions and reasons

- **Models run in their own programs, and requests are passed on untouched** where possible. Requests stay in memory only.
- **llama-server gets no disk cache or slot path,** so it cannot write conversations to disk. Basalt's store for conversations on disk is off by default and stays off.
- **Downloads use Windows' own HTTPS,** for its certificates and proxy settings.
- **Unknown model names get the current model** on request calls, but `/x/` calls answer 404 instead of acting on it.
- **Websites are refused,** so no page the user visits can use the models.
- **Context is never changed by the tray on its own.** The app decides when ([gateway.md](gateway.md)).
- **Add-ons are turned off when their files change,** so only what the user approved runs.
- **Updates install only signed releases,** so someone who gets into the GitHub account cannot push a program out.
- **A model is never split between two PCs.** Each request runs whole on one.
