# QwkTray

A tray app for Windows and Linux that runs AI models on your own PC and shares them between your apps. It loads a model when an app asks for it, and frees the memory when it's idle.

<p>
  <img src="docs/images/panel-dark.png" width="340" alt="The QwkTray panel, dark theme">
  <img src="docs/images/panel-light.png" width="340" alt="The QwkTray panel, light theme">
</p>

*The pictures show example models and readings.*

## Light on your PC

QwkTray itself uses around **16 MB of memory**, with almost no CPU usage normally. It's a native app written in Rust, in a single 14 MB program. The models and the programs that run them use their own memory on top.

LM Studio uses [around 700 MB](https://techfuelhq.com/self-hosted/ollama-vs-lm-studio-rtx-5080-2026/) with no model loaded. QwkTray leaves more memory and performance for your models, especially on consumer setups, where resources are tight.

## What it does

- **See how your model is doing:** VRAM, RAM, context, speed, GPU temperature and more.
- **Start, stop, load and unload** from the panel or the tray icon.
- **One address for every model:** OpenAI-compatible, and it answers Ollama apps too.
- **Takes turns on the graphics card:** models are unloaded to make room, and an answer in progress is never cut off.
- **A default model:** it waits loaded, on standby or not at all while nothing else runs, and comes back after another model was used.
- **Get a model:** pick one that suits your PC, or paste a Hugging Face link.
- **Pictures and voice:** connect ComfyUI, SwarmUI or an OpenAI-compatible image app, or add speech model packs.
- **Claude tools:** optionally let Claude Desktop or Claude Code make speech and pictures with your local models.
- **Sharing:** off by default. Turn it on for your Tailscale devices or your local network.
- **Multi-device sharing (experimental):** pair a second PC with QwkTray. One can run the other's requests, or both share the work. Off by default, and encrypted.

A small widget can stay on screen instead of the whole panel:

<img src="docs/images/widget.png" alt="The small widget showing status and VRAM">

### Models

<img src="docs/images/models.png" width="700" alt="The Models settings page">

### Installs

<img src="docs/images/get-a-model.png" width="700" alt="The Installs page">

### Connect your apps

<img src="docs/images/connections.png" width="700" alt="The Connections settings page">

### Share the work between two PCs (experimental)

<img src="docs/images/multi-device.png" width="700" alt="The Multi-device settings page">

### Arrange the panel your way

<img src="docs/images/panel-editor.png" width="700" alt="The panel editor">

## What you need

- Windows (it's made on Windows 11), or [Linux](docs/linux.md) with GNOME or another desktop.
- A graphics card. NVIDIA is what it's made for; the Installs page uses llama.cpp's Vulkan build on other cards.
- Something to run models with: [llama.cpp](https://github.com/ggml-org/llama.cpp) for GGUF files, or [Strata](https://github.com/Niko1221/Strata) for bigger models. Settings › Installs can set these up for you. [Basalt](https://github.com/jesdga95/basalt) works too, if you have it.

## Download

Get `QwkSetup.exe` from the [latest release](https://github.com/lightkuro/QwkTray-Model-Manager/releases/latest). It installs QwkTray, and [QwkChat](https://github.com/lightkuro/QwkChat-Multimodal) if you leave it ticked, for your Windows user only, without admin rights.

The programs aren't code-signed, so Windows SmartScreen may warn you.

On Linux, get the `.deb`, the `.tar.gz` or the AppImage from the same page. [docs/linux.md](docs/linux.md) says how to install them and what differs.

## Build it

On Linux: [docs/linux.md](docs/linux.md#build-it). On Windows, you need a recent stable [Rust](https://rustup.rs) with the Microsoft C++ build tools.

```powershell
cargo build --release
```

The app is `target\release\QwkTray.exe`. Put it in a folder of its own, because it keeps its settings and logs beside itself.

Tests, a build you can share, the installer and releases: [docs/building.md](docs/building.md). How the code fits together: [docs/how-it-works.md](docs/how-it-works.md).

## First run

A fresh install looks for nothing until you say what it may look for. Pick those on the Welcome page, or click **Get a model**. Then give your apps this address, with any text as the API key:

```
http://127.0.0.1:8090/v1
```

The app has a built-in guide. [All the docs](docs/README.md) also cover fixing problems, the settings file and the gateway for app makers. They come with the app, as Markdown that you can give to an LLM.

## Privacy and safety

- Models run on your PC. QwkTray goes online when you ask it to download something or to check for updates.
- The log notes which app asked which model and when, never what was said.
- The gateway has no password. Sharing on your local network lets anyone on that network use everything the gateway offers: your models, loading and unloading them, and ComfyUI if you connected it.

## QwkChat

The **Chat** button opens [QwkChat](https://github.com/lightkuro/QwkChat-Multimodal), the companion chat app. The installer sets it up; by hand, put `QwkChat.exe` in the same folder as `QwkTray.exe`.

## License

Copyright 2026 Lightkuro

[GPL-3.0](LICENSE). The interface is built with [Slint](https://slint.dev). The other software in it is listed in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt), and for Linux in [THIRD-PARTY-NOTICES-LINUX.txt](THIRD-PARTY-NOTICES-LINUX.txt).

QwkTray is an independent project, not affiliated with or endorsed by Alibaba or the Qwen team.
