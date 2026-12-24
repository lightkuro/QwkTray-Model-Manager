# QwkTray

A Windows tray app that runs AI models on your own PC and shares them between your apps. It loads a model when an app asks for it, and frees the memory when it's idle.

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
- **Get a model:** pick one that suits your PC, or paste a Hugging Face link.
- **Pictures and voice:** connect ComfyUI, SwarmUI or an OpenAI-compatible image app, or add speech model packs.
- **Claude tools:** optionally let Claude Desktop or Claude Code make speech and pictures with your local models.
- **Sharing:** off by default. Turn it on for your Tailscale devices or your local network.

A small widget can stay on screen instead of the whole panel:

<img src="docs/images/widget.png" alt="The small widget showing status and VRAM">

### Models

<img src="docs/images/models.png" width="700" alt="The Models settings page">

### Get a model

<img src="docs/images/get-a-model.png" width="700" alt="The Get a model page">

### Connect your apps

<img src="docs/images/connections.png" width="700" alt="The Connections settings page">

### Arrange the panel your way

<img src="docs/images/panel-editor.png" width="700" alt="The panel editor">

## What you need

- Windows. It's made on Windows 11.
- A graphics card. NVIDIA is what it's made for; "Get a model" uses llama.cpp's Vulkan build on other cards.
- Something to run models with: [llama.cpp](https://github.com/ggml-org/llama.cpp) for GGUF files, or [Strata](https://github.com/Niko1221/Strata) for bigger models. "Get a model" can set these up for you.

## Download

Get `QwkSetup.exe` from the [latest release](https://github.com/lightkuro/QwkTray-Model-Manager/releases/latest). It installs QwkTray, and [QwkChat](https://github.com/lightkuro/QwkChat-Multimodal) if you leave it ticked, for your Windows user only, without admin rights.

The programs aren't code-signed, so Windows SmartScreen may warn you.

## Build it

You need a recent stable [Rust](https://rustup.rs) with the Microsoft C++ build tools.

```powershell
cargo build --release
```

The app is `target\release\QwkTray.exe`. Put it in a folder of its own, because it keeps its settings and logs beside itself.

To share a program you built, use `tools\release.ps1` (PowerShell 7). It keeps your Windows user name and folders out of it. `python tools\third_party_notices.py` updates the [license notices](THIRD-PARTY-NOTICES.txt) that go with it.

`installer\build.ps1` makes the installer. It needs [Inno Setup](https://jrsoftware.org/isinfo.php) and [QwkChat's source](https://github.com/lightkuro/QwkChat-Multimodal) in a folder beside this one.

To publish a release, raise the version in `Cargo.toml`, run `installer\build.ps1` and attach the three files it makes: `QwkSetup.exe`, `latest.json` and `latest.json.sig`. **Settings › General › Updates** only installs what was signed with the release key (`installer\new-key.ps1`), so a fork needs its own key and address in `src/update.rs`.

## First run

A fresh install looks for nothing until you say what it may look for. Pick those on the Welcome page, or click **Get a model**. Then give your apps this address, with any text as the API key:

```
http://127.0.0.1:8090/v1
```

The app has a built-in guide, also in [docs/guide.md](docs/guide.md). Writing an app that uses the gateway? See [docs/gateway.md](docs/gateway.md).

## Privacy and safety

- Models run on your PC. QwkTray goes online when you ask it to download something or to check for updates.
- The log notes which app asked which model and when, never what was said.
- The gateway has no password. Sharing on your local network lets anyone on that network use your models.

## QwkChat

The **Chat** button opens [QwkChat](https://github.com/lightkuro/QwkChat-Multimodal), the companion chat app. The installer sets it up; by hand, put `QwkChat.exe` in the same folder as `QwkTray.exe`.

## License

Copyright 2026 Lightkuro

[GPL-3.0](LICENSE). The interface is built with [Slint](https://slint.dev). The other software in it is listed in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

QwkTray is an independent project, not affiliated with or endorsed by Alibaba or the Qwen team.
