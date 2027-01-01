# QwkTray's files and settings

QwkTray keeps its settings, logs and add-ons beside `QwkTray.exe`. All settings are in one file there, `tray-settings.json`. Quit the tray before you edit it. Something not working? See [troubleshooting.md](troubleshooting.md).

## Files QwkTray keeps beside QwkTray.exe

The installer puts the app in `%LOCALAPPDATA%\Programs\QwkTray` unless you choose another folder. **Settings › General** shows the folder and opens it. (On Linux it's the folder with the settings.)

| File or folder | What it is | Safe to delete (tray closed) | Private |
|---|---|---|---|
| `tray-settings.json` | All settings and your model list | Yes, but everything resets | Has folder paths, which may include your user name |
| `tray-settings.damaged-<date>.json` | A copy of a settings file that couldn't be read ([what happens then](#how-to-edit-tray-settingsjson-safely)) | Yes, once you have your settings back | As above |
| `two-pcs.json` | The paired PC: its name, addresses and the shared secret, encrypted for your Windows user | Yes. You then pair again | **Yes. Don't share it** |
| `logs\` | [Logs](troubleshooting.md#where-the-qwktray-logs-are), process ids, speed test backups | Yes. With a llama.cpp or Basalt model running, the tray can then no longer stop it | Paths, app and model names |
| `extensions\` | Model packs: one file per voice or image server | No, unless you want to lose them | Paths |
| `services\` | Config files the tray writes for voice and image servers | Yes. Written again at each start | Paths |
| `addons\` | Add-on programs you put there ([addons.md](addons.md)) | Removes the add-ons | Depends on the add-on |
| `addons-data\` | Each add-on's own settings and logs | Removes their settings | Depends on the add-on |
| `docs\` | These pages (installer copies) | Yes | No |

## Files and folders QwkTray keeps elsewhere

| Where | What it is |
|---|---|
| `%USERPROFILE%\QwkTray\Models` | Models from Settings › Installs. Change or open it under "Where downloads go". It's made by the first download, or when you open it there |
| `%USERPROFILE%\QwkTray` (`Speech`, `Images`) | Speech and pictures made through the Claude tools. An older `%USERPROFILE%\QuickLoader` folder is used if it exists |
| `%LOCALAPPDATA%\QwkTray\llama.cpp` | llama.cpp, when the tray downloaded it |
| `%LOCALAPPDATA%\QwkTray\cpu-temperature` | Short-lived downloads while setting up the CPU temperature reading |
| `%ProgramFiles%\QwkTray\CPU temperature` | The CPU temperature helper, if you set it up. Remove it in Settings › Extensions |
| `%TEMP%\QwkSetup-<version>.exe` | A downloaded update |
| Windows registry, `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `QwkTray` | Start with Windows. Task Manager's Startup apps shows it |

A `.part` file in a model folder is an unfinished download.

## Other programs' files that QwkTray reads or changes

| File | What QwkTray does |
|---|---|
| `%LOCALAPPDATA%\Strata\launch\<preset>.json` | Reads the port, idle time and picture support. Changes `lazy_load` for one start, then puts it back. The speed test backs it up and restores it |
| `%APPDATA%\Claude\claude_desktop_config.json` | "Add to Claude Desktop" adds `mcpServers.local-models` and keeps a `.json.bak` copy |
| `%APPDATA%\Jan\settings.json` and Jan's `model.yml` files | Reads them to find Jan's models |
| OpenCode's config | "Point OpenCode here" has Strata write it (`strata connect opencode`) |

## How to edit tray-settings.json safely

The tray holds the settings in memory and writes the whole file back, also when it quits. An edit made while it runs is lost.

1. Quit the tray: **More › Quit tray**, or run `.\QwkTray.exe quit` in its folder.
2. Copy `tray-settings.json` somewhere as a backup.
3. Edit it. Save it as UTF-8.
4. Start the tray and check that your settings are still there.

What happens with a bad file:

| Problem | Result |
|---|---|
| A key is missing | It gets its default |
| An unknown key | Ignored, and gone at the next save |
| Broken JSON, or a value of the wrong type anywhere | **The whole file is ignored and every setting is the default.** The tray first copies it to `tray-settings.damaged-<date>.json`, and Settings opens and says what's wrong and where |
| It can't be read or copied at all | Every setting is the default, and nothing is saved until you restart the tray, so your file stays as it is |
| The file doesn't exist | A fresh start: the Welcome page, only the gateway module on, nothing is searched for |

After a bad file, the tray behaves like an old setup: the gateway, voice and image servers, Claude and sharing modules are on, and llama.cpp models are off. To recover, quit the tray, fix the copy (or use your backup) and save it as `tray-settings.json`. The line and column in the message point at the mistake.

## Example tray-settings.json

A shortened file with made-up values. Keys you leave out keep their defaults.

```json
{
  "extensions": { "gateway": true, "llama": true },
  "gateway_port": 8090,
  "llama_dir": "C:\\tools\\llama.cpp",
  "llama_models": [
    {
      "name": "example-7b",
      "gguf": "D:\\models\\example-7b.gguf",
      "ctx": 16384,
      "port": 8081,
      "args": []
    }
  ],
  "policy": { "llama:example-7b": "keep" },
  "items": [
    { "key": "vram", "bar": true, "sub": true },
    { "key": "cputemp", "bar": false, "sub": false, "other": "cache" }
  ],
  "setups": {
    "llama:example-7b": [
      { "name": "long", "ctx": 65536, "gpu_layers": 999, "cpu_moe": false, "cpu_moe_layers": 0, "args": [] }
    ]
  }
}
```

A **model id** is a Strata preset's name, `llama:<name>` for a llama.cpp model, `basalt:<name>` for a Basalt model, or a voice or image server's id.

In the tables below, "file only" means the app has no control for it.

## Settings: starting and unloading models

| Key | Type | Default | What it does | In the app |
|---|---|---|---|---|
| `start_qwen_at_signin` | bool | `true` | Starts the model server when the tray starts with Windows | General › Start the model at sign-in |
| `load_on_start` | bool | `false` | Loads the model at each start, not at the first request | General › Load the model when starting |
| `idle_unload_min` | number or null | `5` | Minutes without requests before the text model unloads. `0`: never. `null`: llama.cpp and Basalt models stop after 10, Strata keeps its own setting | General › Unload when idle |
| `policy` | object: id to `"keep"` or `"manual"` | `{}` | Absent: Auto. `keep`: the default chat model, or "Keep loaded" for voice and image. `manual`: apps can't load it | Models › a model |
| `default_rest` | `"ready"`, `"standby"` or `"offline"` | `"ready"` | What the default chat model does while no other is used: loaded, its server up without it, or nothing running. llama.cpp and Basalt models have no standby: they go offline | Models › Default model |
| `default_back_min` | number | `5` | Minutes without use of another model before the default one returns | Models › Default model › Comes back after |
| `model_sort` | string | `""` | Order of the chat model lists: `name`, `size`, `context` or `speed`, with `-` before it to turn it around. Empty: as added | Models › Sort |
| `idle_min` | object: id to minutes | `{}` (10) | Idle unload for voice and image servers. `0`: never | The server's page |
| `large` | object: chat model id to bool | `{}` | Loading it unloads all others first. Unset: decided from its size | Models › a model › Large model |
| `thinking` | `"off"`, `"low"`, `"high"` or null | `null` | Default thinking level for Strata, and for Basalt from its next start. llama.cpp models aren't affected | General › Default thinking |
| `thinking_cap` | number | `0` | Most thinking tokens when a request sets none. `0`: no cap | General › Default thinking › Cap |
| `open_opencode_after_start` | bool | `false` | Opens OpenCode after Start | General › Open OpenCode after Start |

## Settings: models and model folders

| Key | Type | Default | What it does | In the app |
|---|---|---|---|---|
| `llama_models` | list, see [below](#llama_models-entries) | `[]` | GGUF models run by llama.cpp | Models |
| `llama_dir` | path | `C:\llama.cpp` | Folder that holds `llama-server.exe` | File only; Installs sets it |
| `basalt_models` | list, see [below](#basalt_models-entries) | `[]` | Models run by Basalt | Models |
| `basalt_dir` | path | `""` | Basalt's folder, with `bin` and `serve` in it | Models › Basalt › Choose its folder |
| `models_dir` | path | `%USERPROFILE%\QwkTray\Models`, written out | Where downloads go | Installs › Where downloads go |
| `get_unfinished` | list | `[]` | Downloads to continue. Written by the tray | Installs |
| `model_folders` | list of paths | `[]` | Folders whose GGUF files are used in place | Models › Model folders |
| `folder_skip` | list of paths | `[]` | Removed models that a rescan leaves out | |
| `preset` | model id or null | `null` | The model in use. `null`: the first one found | Model list on the panel |
| `model_ctx` | object: preset to tokens | `{}` | Context picked for a Strata preset | Models › a model › Context |
| `setups` | object: id to list | `{}` | Profiles: `name`, `ctx`, `gpu_layers`, `cpu_moe`, `cpu_moe_layers`, `args` | Models › a model › Profiles |
| `model_names` | object: id to text | `{}` | Your names for models | Right-click a model › Rename |
| `hidden_models` | list of ids | `[]` | Left out of the panel's list | Right-click › Hide from this list |
| `pinned_models` | list of ids | `[]` | Pinned at the top of the list | Right-click a model |
| `menu_folders` | list | `[]` | Your folders in the model list, in order | Model list › New folder |
| `menu_folder_of` | object: id to folder | `{}` | Which folder a model was moved to | Right-click › Move to folder |

### llama_models entries

| Key | Type | Default | What it does |
|---|---|---|---|
| `name` | text | `""` | The model's id without `llama:`. Keep it unique |
| `gguf` | path | `""` | The model file (the first part of a split one) |
| `ctx` | number | `16384` | Context in tokens (`-c`) |
| `gpu_layers` | number | `999` | Layers on the graphics card (`-ngl`); 999 is all |
| `cpu_moe` | bool | `false` | Keeps a mixture-of-experts model's experts in RAM |
| `cpu_moe_layers` | number | `0` | With `cpu_moe`: only the first N layers' experts. `0`: all |
| `port` | number | `8081` | This server's port; new models take the next free number |
| `args` | list of text | `[]` | More `llama-server` options, one word per item. File only, apart from the switches that add `--mmproj`, `--no-mmproj-offload` and the like |
| `mmproj_off` | path | `""` | The picture and sound file while that is switched off |
| `source` | path | `""` | The model folder it came from. Empty: added by hand |

### basalt_models entries

| Key | Type | Default | What it does |
|---|---|---|---|
| `name` | text | `""` | The model's id without `basalt:`. Keep it unique |
| `file` | path | `""` | The `.basalt` file (the one ending in `-01.basalt` for a model in parts) |
| `ctx` | number | `65536` | Context in tokens (`max-context`) |
| `port` | number | `8110` | This server's port; new models take the next free number |
| `kv` | text | `""` | How the context is stored. Empty: Basalt's default. `compact`: 8 bits, about half the memory. Or a value of Basalt's own `kv` setting, file only |
| `drafter` | text | `""` | Which of its drafters to use: `dflash2`, `dmtp` or `mtp`. Empty: Basalt picks |
| `vision` | bool | `false` | Reads pictures, if the file has the part for it |
| `options` | object | `{}` | More of Basalt's settings for this model, by their names in Basalt's documentation. File only. They win over the ones above, and `null` leaves one out. A name Basalt doesn't know stops its start |

For example, `"options": { "answer-room": 0, "ram-reserve-mib": 4096 }`.

## Settings: gateway, apps and sharing

| Key | Type | Default | What it does | In the app |
|---|---|---|---|---|
| `gateway_port` | number | `8090` | The gateway's port. `0`: no gateway | File only |
| `strata_port` | number | `8080` | Port for Strata's server | Connections › Direct address (advanced) › Port |
| `ollama` | bool or null | `null` | Also answer on port 11434. `null`: yes, unless Ollama is installed in its usual folder | Connections › Work with Ollama apps |
| `hold_secs` | number | `5` | How long the app using the GPU must be quiet before another gets it | Connections |
| `one_app` | bool | `false` | Others wait until the app using the GPU is done | Connections › One app at a time |
| `apps_ctx` | bool | `true` | Apps may load a model with another context | Connections › Apps can change a model's context |
| `share_usage` | bool | `true` | Apps may see which apps use the models | Connections › Privacy |
| `share_tailnet` | bool | `false` | Share with your Tailscale devices | Connections › Share on my tailnet |
| `share_lan` | bool | `false` | Share on your local network, with no password | Connections › Share on my network |
| `tailnet_served` | list of ports | `[]` | Ports Tailscale was asked to forward. Written by the tray; don't edit | |
| `two_lend` | bool | `true` | Lend this PC's card to the paired PC. `false`: Client Only | Multi-device › This PC |
| `two_use` | bool | `true` | Use the paired PC. `false`: Server only. Always on for Client Only | Multi-device › Server only |
| `two_first` | `""`, `"here"` or `"turns"` | `""` | Who goes first when lending. Empty: in turn while it only serves, this PC when it uses the other one too | Multi-device › Who goes first |
| `two_quiet_min` | number | `1` | This PC first: minutes nobody here used a model before the card is lent | Multi-device › Free after |
| `two_send` | `"sooner"`, `"busy"` or `"always"` | `"sooner"` | With `two_use`: when a request goes there | Multi-device › Use the other PC |
| `two_keep` | bool | `false` | With `two_use`: a picture or speech that would unload a model here goes to the paired PC, if it can take it now. Also lists voice and image models only that PC has | Multi-device › Keep the loaded model |
| `two_wait` | bool | `true` | Client Only: wait while the other PC is busy | Multi-device › When the other PC is busy |
| `two_fallback` | bool | `false` | Client Only: run requests here while the other PC can't be reached | Multi-device › When it can't be reached |
| `two_lan` | bool | `true` | Pair and share over the local network | Multi-device › Over the local network |
| `two_paused` | bool | `false` | Lending is paused | Multi-device, or the panel |
| `two_only` | list of ids or null | `null` | Models the other PC may use. `null`: all | Multi-device › Models it can use |
| `two_tailnet` | bool | `true` | Pair and share over Tailscale | Multi-device › Over Tailscale |
| `two_port` | number | `8097` | Port for multi-device sharing | File only |
| `two_served` | number or null | `null` | Written by the tray; don't edit | |

The pairing secret isn't in this file. It's in `two-pcs.json`.

## Settings: images, voices and Claude

| Key | Type | Default | What it does | In the app |
|---|---|---|---|---|
| `default_voice` | id | `"breeze"` | Voice model when a request names none | Claude › Default voice |
| `default_image` | id | `""` (the first) | Image app when a request names none | Extensions › Make default |
| `comfy_workflow` | text | `"default"` | ComfyUI workflow for image requests: a file name without `.json` | File only |
| `comfy_workflows` | path | `C:\AI\comfy-workflows` | Folder of ComfyUI "Export (API)" files, with `{{prompt}}` marked | File only |
| `mcp_enabled` | bool | `false` | Claude may use the local models | Claude › Let Claude use these models |
| `mcp_models` | list of ids | `["breeze","drama-3","comfyui"]` | The models Claude may use | Claude › Models Claude can use |
| `mcp_images` | `"image"` or `"path"` | `"image"` | Claude gets the picture, or only where it's saved | Claude › Pictures |
| `output_dir` | path | `%USERPROFILE%\QwkTray`, written out | Where Claude's speech and pictures are saved | Shown on the Claude page |

## Settings: modules and add-ons

| Key | Type | Default | What it does | In the app |
|---|---|---|---|---|
| `extensions` | object of bools | only `gateway` on, on a fresh install | `llama`, `basalt`, `folders`, `gateway`, `services`, `mcp`, `sharing`, `two`, `hotspot`, `cputemp` | Extensions |
| `addons` | object: folder to `{ "on", "hash" }` | `{}` | Add-ons you allowed, with a fingerprint of their files | Extensions › Add-ons |
| `look_for` | list or null | `[]` on a fresh install | What the tray may search for: `strata`, `llama`, `jan`, `opencode`. `null`: everything | Welcome page › What to look for |
| `setup_done` | bool | `false` | The Welcome page was finished or skipped | |
| `autostart_registered` | bool | `false` | Internal. Start with Windows is in the registry, not here | General › Start with Windows |

Turning `gateway` off in the app also turns off `services`, `mcp` and `two`. `folders` needs `llama`.

## Settings: panel, tray icon and alerts

| Key | Type | Default | What it does | In the app |
|---|---|---|---|---|
| `items` | list, see [below](#items-entries) | 9 readings | What the panel shows, in order | Panel |
| `bar_style` | `"main"` or `"bars"` | `"main"` | One big bar plus 3 small ones, or 3 small bars | Panel › Big bar on top |
| `small_style` | `"row"`, `"stack"`, `"pie"` | `"row"` | Side by side, stacked, or rings | Panel |
| `bar_split` | bool | `false` | The models' part of a bar gets its own color | Panel › Show the models' part |
| `buttons` | list, up to 2 | `["web","restart"]` | `web`, `restart`, `chat`, `opencode`, `copy`, `logs` | Panel |
| `close_on_blur` | bool | `false` | The panel closes when you click away | Tray › When you click away |
| `mini_on_blur` | bool | `false` | It shrinks to the widget instead | Tray › When you click away |
| `mini_widget` | bool | `true` | The panel can shrink to a small widget | Tray › Mini widget |
| `mini_stats` | list, up to 2 | `["status"]` | `status`, `vram`, `ram`, `context`, `speed`, `perf`, `temp`, `hotspot`, `cpu`, `cputemp`, `last`, `shared` | Tray › Mini widget › Shows |
| `mini_shape` | `"row"`, `"square"`, `"icon"` | `"row"` | The widget's shape | Mini widget › Shape |
| `mini_form` | `"text"`, `"bar"`, `"pie"` | `"text"` | How it shows readings | Mini widget › Readings as |
| `mini_logo` | `"dot"`, `"color"`, `"pie"` | `"dot"` | The widget's logo | Mini widget › Logo |
| `icon_style` | `"dot"`, `"color"`, `"pie"` | `"dot"` | The tray icon | Tray › Tray icon |
| `pie_metric` | `"vram"`, `"ram"`, `"context"` | `"vram"` | What a pie fills with | Tray › The pie shows |
| `status_words` | object: state to text | `{}` | Your words for `ready`, `unloaded`, `loading`, `working`, `down` (20 characters) | Tray › Status names |
| `status_names` | text | `"online"` | Older word sets: `online`, `loaded`, `idle` | File only |
| `movable` | bool | `true` | Drag the panel by its top | Tray › Move by dragging the top |
| `panel_pos` | `[x, y]` or null | `null` | Where you dragged it, in pixels | Tray › Back to the tray resets it |
| `notifications` | bool | `true` | Windows notifications | Alerts › Notifications |
| `memory_alert` | bool | `true` | Warn when RAM or VRAM is almost full | Alerts › Memory almost full |
| `memory_alert_pct` | number | `90` | The level for that warning | Same, slider |
| `slowdown_alert` | bool | `true` | Warn about slowdowns and thrashing | Alerts › Slowdowns and thrashing |
| `pick_dir` | path | `""` | Folder of the last picked file | File only |

The tray also stores measurements: `speed_tests` (id to `tok_s`, `on`, `setup`), `load_secs` and `last_speeds`. Delete them to reset the progress bar and speed history.

### items entries

`key`, `bar` and `sub` are all required in each entry. A missing one makes the whole file invalid.

| Key | Type | What it does |
|---|---|---|
| `key` | text | `vram`, `ram`, `context`, `gpu`, `cache`, `shared`, `speed`, `perf`, `temp`, `hotspot`, `cpu`, `cputemp`, `last`, `requests`, `uptime` |
| `bar` | bool | A bar, not a number. Not possible for `speed`, `temp`, `hotspot`, `cputemp`, `last`, `requests`, `uptime` |
| `sub` | bool | The item's own option: size (`vram`, `ram`, `context`), trend (`speed`), tok/s (`perf`), °F (temperatures), clock (`last`) |
| `other` | text, optional | The reading shown while this one has no data |

At most 6 numbers are kept.

## Voice and image servers: model packs in the extensions folder

Each server is one JSON file, `extensions\<id>.json`. Switched off, it's named `<id>.json.off`. Removed ones move to `extensions\removed`. **Settings › Extensions › Model packs** has Open folder and Reload.

```json
{
  "id": "example-voice",
  "label": "Example voice",
  "kind": "voice",
  "backend": "audiocpp",
  "exe": "D:\\speech\\audiocpp_server.exe",
  "model": "D:\\speech\\example.gguf",
  "port": 8100,
  "vram_gb": 4.0,
  "ram_gb": 1.0
}
```

| Key | Default | What it does |
|---|---|---|
| `id` | required | What apps send as `model` |
| `backend` | required | `breeze`, `audiocpp`, `comfy`, `swarm` or `openai-image` |
| `port` | required | The server's port |
| `kind` | `"voice"` | `voice`, `image` or `hearing` (speech to text) |
| `label`, `description` | `""` | Shown in the app |
| `exe`, `model` | `""` | The server program and model file (ComfyUI: its `python.exe` and the folder with `main.py`). Both must exist unless `external` is true |
| `args` | `[]` | More options for the server. Look for secrets here before sharing a pack |
| `vram_gb`, `ram_gb` | `4`, `1` | Estimated memory. An `audiocpp` pack with `vram_gb` 0 runs on the CPU |
| `large` | `false` | Loading it unloads everything else |
| `cpu_expert_layers` | `0` | audio.cpp: expert layers kept in RAM (0 to 40) |
| `family` | `""` | audio.cpp: the model family |
| `external` | `false` | An app of yours, reached at its port |
| `start_file` | `""` | For an external app: the `.bat`, `.cmd` or `.exe` that starts it |

A file that doesn't parse (also one with a BOM) is listed with the reason and not loaded.

## Ports QwkTray uses and how to change them

| Port | For | Change it |
|---|---|---|
| 8090 | The gateway, on `127.0.0.1` and `::1`. Sharing uses the same number | `gateway_port` in the file, then restart |
| 11434 | Ollama's API | Fixed. On or off in Connections › Work with Ollama apps |
| 8080 | Strata | Connections › Direct address (advanced) › Port (1024 to 65535) |
| 8081 and up | One per llama.cpp model | `llama_models[].port` in the file |
| 8110 and up | One per Basalt model | `basalt_models[].port` in the file |
| 8097 | Multi-device sharing | `two_port` in the file. When pairing, type the other PC's `address:port` |
| Per pack | Voice and image servers. Usual ones: ComfyUI 8188, SwarmUI 7801, OpenAI-compatible 8000 | `port` in the pack |
