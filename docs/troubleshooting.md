# Troubleshooting QwkTray

Start with the tray's log, `logs\tray.log` beside `QwkTray.exe`, and the message the app or the panel showed. **More › Open in › Logs folder** opens the folder. For everyday use, see [guide.md](guide.md).

## Where the QwkTray logs are

All are in `logs\` beside `QwkTray.exe`.

| File | What it holds |
|---|---|
| `tray.log` | Starts, gateway requests, loading and unloading, warnings, crashes (`PANIC:`) |
| `tray.old.log` | The previous part. `tray.log` moves there when it passes 512 KB |
| `llama.log` | Output of the last `llama-server` started, with its command line. Overwritten each time |
| `basalt.log` | The same for Basalt. Its settings for a model are in `basalt-<name>.json`. The engine's own log is under `%USERPROFILE%\.cache\basalt` |
| `last-start.log`, `last-stop.log` | Output of the last Strata start and stop |
| `last-connect.log` | Output of "Point OpenCode here" |
| `service-<id>.log` | Output of a voice or image server's last start |
| `strata-install.log`, `strata-get.log` | Installing Strata and downloading its models |

A gateway request is one line. It never holds the prompt or the answer:

```
2026-01-02 10:00:00 gateway POST /v1/chat/completions llama:example 503 12 ms (Example App)
```

The parts are the method, path, model (`-` if none), HTTP status, time and app. Status 499 means the app gave up. The error text isn't logged; the app receives it. Quick successful "are you there" checks aren't logged.

## Command line options

| Command | What it does |
|---|---|
| `QwkTray.exe` | Starts the tray. If it runs already, opens the panel |
| `QwkTray.exe --probe` | Reads everything once and prints what the panel would show |
| `QwkTray.exe start`, `stop`, `load`, `unload` | Acts on the model in use |
| `QwkTray.exe panel`, `settings`, `chat` | Opens the panel, settings or QwkChat |
| `QwkTray.exe halt`, `resume` | Turns Keep offline on or off |
| `QwkTray.exe speed-test`, `benchmark` | Tests the model in use, or every model without a result |
| `QwkTray.exe --updates` | Opens Settings and checks for updates |
| `QwkTray.exe quit` | Quits the running tray |
| `QwkTray.exe --mcp` | MCP server for Claude, over standard input and output. Not for typing by hand |
| `QwkTray.exe --autostart` | Used by Start with Windows |

The tray is a window program, so pipe `--probe` to see its text in PowerShell:

```powershell
.\QwkTray.exe --probe | Out-String
```

## Check the gateway from PowerShell

These only read. Replace 8090 if you changed the port.

```powershell
Invoke-RestMethod http://127.0.0.1:8090/health
Invoke-RestMethod http://127.0.0.1:8090/v1/models | ConvertTo-Json -Depth 5
Invoke-RestMethod "http://127.0.0.1:8090/v1/models?all=1" | ConvertTo-Json -Depth 5
Invoke-RestMethod "http://127.0.0.1:8090/x/info?model=llama:example" | ConvertTo-Json -Depth 5
Invoke-RestMethod http://127.0.0.1:8090/x/queue | ConvertTo-Json -Depth 5
Invoke-RestMethod http://127.0.0.1:8090/x/memory | ConvertTo-Json -Depth 5
```

| Call | A healthy answer |
|---|---|
| `/health` | `status` is `ok`, `gateway` is `qwen-tray`, `name` is `QwkTray`. It says nothing about whether a model works |
| `/v1/models` | A `data` list with your chat models. `?all=1` adds voice, image and speech to text, with `loaded` |
| `/x/info?model=<id>` | `ctx`, `max_ctx`, `fits_ctx`, `loaded`, `vision` and more. Loads nothing |
| `/x/queue` | Empty `sessions` and `waiting` when nobody is waiting |
| `/x/memory` | `vram` and `ram` with `used_gb`, `total_gb`, `free_gb`; `models` shows the room left |

All calls are in [gateway.md](gateway.md).

## The gateway doesn't answer

**How to tell:** `/health` says it couldn't connect, or Settings › Connections shows "Off, or its port is taken (see the log)".

1. Is the tray running? Look for its icon.
2. Is **Model gateway** on in Settings › Extensions? In version 1.0.0 it was off until you turned it on.
3. Is **More › Keep offline** on? It closes the gateway. Turn it off.
4. Is `gateway_port` `0` or another number? See [the ports](settings.md#ports-qwktray-uses-and-how-to-change-them).
5. Look in `tray.log` for `gateway on http://127.0.0.1:8090`, or the error below.

## The port is already in use

**How to tell:** `tray.log` has `gateway: port 8090 unavailable (...)`, or the panel says "Port 8080 is taken by another program", or "Something else is serving port 8081, not a llama-server the tray started."

Find what has it:

```powershell
Get-NetTCPConnection -LocalPort 8090 -State Listen | ForEach-Object { Get-Process -Id $_.OwningProcess }
```

Close that program, or [change the port](settings.md#ports-qwktray-uses-and-how-to-change-them). After closing it, restart the tray so the gateway tries again.

## The model won't start

**How to tell:** a notification or the panel says "The model didn't start", "<name> didn't start", "Couldn't load the model" or "Couldn't stop llama.cpp". An app gets `<id> didn't start`, with the reason when there is one.

For llama.cpp models, read the end of `logs\llama.log`.

| Message or sign | What to do |
|---|---|
| `...llama-server.exe isn't there` | Set `llama_dir` in [the settings](settings.md#settings-models-and-model-folders), or get a model, which downloads llama.cpp |
| `....gguf isn't there` | The file moved. Scan the model folder again, or add the model again |
| `couldn't run llama-server: ...` | Windows refused to run it; the message says why |
| "llama.cpp needs Microsoft's Visual C++ runtime" | Install it with the button on Settings › Installs |
| "llama.cpp doesn't run on this PC (...)" | The downloaded build failed to run |
| Out of memory, or an unknown option in `llama.log` | See [out of memory](#out-of-memory-the-model-doesnt-fit), or check the model's `args` |

For Basalt models, read the end of `logs\basalt.log`. In Basalt's folder, `.\bin\basalt.exe doctor` checks the installation.

| Message or sign | What to do |
|---|---|
| "Choose Basalt's folder first" or `...basalt.exe isn't there` | Choose the folder in Settings › Models › Basalt |
| "It has no Python environment yet (.venv)" | Run `uv sync` in Basalt's folder, as its install guide says |
| "NVIDIA's cuBLAS files ... aren't in its bin folder" | Install NVIDIA's CUDA 13 toolkit, or put its two cuBLAS files into Basalt's `bin` folder |
| "use launch.py ... to prepare", or "the drafter's shapes do not fit" | This Basalt version can't use the file as it is. Use the version the file was made for |
| An unknown setting in `basalt.log` | Check the model's `options` in the settings file, or whether this Basalt is too old |
| It refuses to start for lack of memory, or for the context | Pick a smaller context, turn on Compact context, or close other programs |
| It starts but is slow, and `basalt.log` says "experts on SSD" | It doesn't fit in graphics memory and RAM together. Close other programs, or use a smaller file |

For Strata models, read `logs\last-start.log`. Check that Strata starts the same preset on its own.

If a model is missing from the list, check that **llama.cpp models**, **Basalt models** (and **Model folders**) are on in Extensions, and that Strata may be searched for on the Welcome page.

## Out of memory, the model doesn't fit

**How to tell:** "RAM almost full", "VRAM almost full", or an app gets one of these:

- `<id> needs about N GB of VRAM; the card has M GB for models`
- `<id> doesn't fit beside the models kept loaded`
- `<id> is kept loaded and needs the whole GPU`

What to do:

1. Close other programs that use the card.
2. Lower the context (Settings › Models, then the model).
3. Turn off pictures and sound on the model's page, or turn on **Keep it in normal RAM**.
4. For a mixture-of-experts model, turn on **Experts in RAM**.
5. Set other models from "Keep loaded" to Auto.
6. Pick a smaller model or file.

## Answers are slow

**How to tell:** Speed is far below the model's benchmark, or a notification says so.

| Message | Meaning and fix |
|---|---|
| "The model spilled out of VRAM" | Part of it moved to shared memory. Free VRAM, then Unload and Load |
| "The model is thrashing" | Experts are read from disk because RAM is full. Close programs |
| "The model slowed down" | Another program may use VRAM, or the context is large. Start a new chat or lower the context |

If only the first answer is slow, the model is loading. If it reloads between answers, two apps are taking turns, or "Unload when idle" is short. See [sharing the GPU](guide.md#sharing-the-gpu).

## A request waits or says another app is using the GPU

**How to tell:** the panel shows who is waiting, or `/x/queue` lists it. An app gets `<name> is using the GPU` or `another app is ahead in line`.

Press **Let it in** on the panel, or change the wait and "One app at a time" in Settings › Connections. `<id> is set to load only from the tray` means the model is Manual: load it yourself or set it to Auto.

## An app doesn't see the models, or gets the wrong one

- Give it `http://127.0.0.1:8090/v1` and any API key. See [connect apps](guide.md#connect-apps).
- Run `/v1/models`. If your model is there, refresh the app's list.
- Voice and image models are only in `/v1/models?all=1`. They need **Voice & image servers** on in Extensions.
- An unknown model name is not an error: the app gets the model in use.
- `not a gateway path` (404) means the app added a wrong path to the address.
- `no text model is set up` (503): add a model first.
- An app in Docker can't use `127.0.0.1`. Use `host.docker.internal`.
- `the model's server on port N didn't answer` (502): the model server stopped. Read its log.

## An Ollama app doesn't work

**How to tell:** Settings › Connections says "Port 11434 is taken: is Ollama itself running?" or "Off: apps that only know Ollama won't find the models". The log may have `Ollama's port 11434 is taken`.

1. Turn on **Work with Ollama apps** there. The gateway must be on.
2. If Ollama runs, quit it. The tray tries the port again every 30 seconds.
3. Or give the app the gateway's port, 8090, in place of 11434.

Models can't be pulled, created or deleted from an app (`models are managed in QwkTray`). `suffix` requests are refused. See [Ollama's API](gateway.md#ollamas-api).

## A website or web page is refused with 403

| Error | Why and fix |
|---|---|
| `websites may not use this PC's models` | Meant to be so. Use a desktop app, an extension, or a page served from `localhost` |
| `a page that doesn't say where it's from may only read: serve it from localhost instead` | The page was opened as a file. Serve it from `localhost` |
| `this address isn't this PC's own: ...` | A proxy or tunnel used its own domain. Make it send `Host: localhost` |
| `another site may not start this: open it yourself` | A website linked to `/comfy` while ComfyUI wasn't running |

## A context change is refused

**How to tell:** `/x/load` with `ctx` answers with an error.

| Error | Fix |
|---|---|
| `the user turned off changing a model's context from apps` (403) | Turn on "Apps can change a model's context" in Connections |
| `<id> isn't a chat model: it has no context to set` (400) | Don't send `ctx` |
| `ctx is in tokens: 1024 at least` (400) | 64K is 65536, not 64 |
| `<id> was made for N tokens at most` (400) | Ask for less |
| `N tokens would take about ... GB of VRAM ...: M fits` (409) | Ask for M or less |

An answer that says the prompt is too long comes from the model's server: raise the context or shorten the chat.

## A download stopped or failed

Press **Continue** on Settings › Installs. It goes on from the `.part` file, also after a restart.

| Message | Fix |
|---|---|
| "couldn't connect: is this PC online?", "the connection was lost", "the server is busy (N)" | Check the network and try again |
| "Not enough space: ..." or "the disk is full" | Free space, or change "Where downloads go" |
| "... didn't match its published checksum, so it was deleted. Try again" | Get it again |
| "the site wants you to sign in or accept terms for this one" | Pick another copy of the model |
| "... isn't there, or it's private" | Check the link |

## There's no CPU temperature

Windows can't read it by itself. In Settings › Extensions, press **Get** beside CPU temperature, then add CPU temp to the panel. MSI Afterburner, HWiNFO (Shared Memory Support on) or Core Temp also work.

| Message | Fix |
|---|---|
| "Not set up: it needs administrator approval." | Press Get again and approve |
| "PawnIO is installed but not running yet. Restart Windows, then press Get again." | Do that |
| "PawnIO doesn't support this processor." or "PawnIO runs, but gave no temperature for this processor." | Use one of the other programs |
| "QwkTemp.exe is missing from QwkTray's folder. Install QwkTray again." | Reinstall |

`CPU temperature helper didn't start (error N)` in `tray.log` gives Windows' error number.

## Multi-device pairing fails

Both PCs need to be set to **Default (Server/Client)** or **Client Only** in Settings › Multi-device, with a way to reach each other on: the local network or Tailscale. See [the steps](guide.md#multi-device-sharing). A code works once, for 10 minutes, and is turned off after 10 wrong tries.

| Message | Fix |
|---|---|
| "That address can't be right: it looks like 192.168.1.20" | Type the address the other PC shows |
| "The code has 16 letters and digits" | Type the whole code |
| "There's no PC called ... here" | Use the IP address |
| "That PC doesn't answer. Is the code showing there, and does its firewall let QwkTray in?" | Allow QwkTray on private networks, on port 8097 |
| "The code isn't right, or it's used up: show a new one there" | Show a new code |
| "The other PC answered something else: is it the same version?" | Update both |
| "it doesn't know this PC any more: pair them again" | Unpair and pair |
| "the pairing can't be read by this Windows user: pair again" | Pair again |
| "Couldn't listen on ..." | Another program has the port |

A VPN can hide the local network address. If a request stays on this PC, check that both have the same model file with enough context there.

## An image app or voice server doesn't start

Read `logs\service-<id>.log`.

| Message | Fix |
|---|---|
| "... isn't running: start it, or pick its start file in Settings › Models" | Do either |
| "... isn't installed (... / ...)" | Correct `exe` and `model` in [the pack](settings.md#voice-and-image-servers-model-packs-in-the-extensions-folder) |
| "... stopped while starting: ..." | The end of the message is the last log line |
| "... didn't answer within 10 minutes" | Start it by hand and check its port |
| "no image app is set up" | Settings › Extensions › Add an image app |
| "no image workflow ... yet: add one there" | Export a ComfyUI workflow (API) into that folder |
| "ComfyUI failed on this workflow (see its log)" | Run the workflow in ComfyUI |

## An update fails

Settings › General › Updates.

| Message | Fix |
|---|---|
| "Couldn't check: ..." or "GitHub is limiting requests just now." | Try again later |
| "Close QwkChat, then click Update again." | Do that |
| "Couldn't download: ..." or "Couldn't start the installer: ..." | Try again, or run the installer from the release page |
| "The latest release isn't signed with this app's key, so it was left alone." | Don't install it by hand without checking the source |

A copy that wasn't installed shows **Open download page**.

## My settings reset themselves

**How to tell:** Settings opens with "Your settings couldn't be read", and `tray.log` has `the settings file can't be read`.

The file was damaged, usually by a hand edit. The tray then starts with the usual settings and keeps your old file beside it, as `tray-settings.damaged-<date>.json`.

1. Quit the tray.
2. Fix the mistake in the copy. The message says the line and column.
3. Save it as `tray-settings.json`, over the new one, and start the tray.

If the message says that the file couldn't be copied, fix `tray-settings.json` itself. The tray saves nothing until then. See [editing safely](settings.md#how-to-edit-tray-settingsjson-safely).

## The panel freezes or the tray closes

Look in `tray.log` and `tray.old.log` for `PANIC:`, `the window stood still for` or `the window was busy for`, and the lines before them.

## Asking an LLM for help

Give it:

1. This page and [settings.md](settings.md). Add [gateway.md](gateway.md) for an app's problem. With the gateway on, `http://127.0.0.1:8090/docs/all.md` has every page in one.
2. What you did, the exact error text, and the QwkTray version (Settings › General › Updates).
3. The `tray.log` lines around the problem, about 30.
4. The last lines of the matching log: `llama.log`, `last-start.log` or `service-<id>.log`.
5. The output of `--probe`, or the matching gateway call.
6. Only the part of `tray-settings.json` that matters.

Remove first:

- Your user name in paths (`C:\Users\<name>\...`).
- PC names, Tailscale names, network addresses and pairing codes.
- Keys or tokens in `args` of models, packs or add-ons.
- App and model names you'd rather keep private.
- Anything from a chat. Read server and add-on logs before you send them: the tray doesn't control what they write.

Never send `two-pcs.json`.
