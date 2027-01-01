# Start here
QwkTray runs the AI models on this PC and shares them between your apps. It loads a model when an app asks for it, and frees the memory when it's idle.

## Use it in three steps
1. **Pick a model.** Click the model's name at the top of the panel.
2. **Press Start.** Or just use an app: the tray starts the model for it.
3. **Connect your apps.** Give each one this address, with any text as the API key:

```
http://127.0.0.1:8090/v1
```

## The panel
- **Load / Unload:** puts the model in memory, or frees it.
- **Stop:** shuts the model's server down.
- **Chat:** opens QwkChat.
- **Keep offline:** in the More menu. Nothing can start until you turn it off.
- **Last speed:** while a model isn't loaded, Speed shows how fast its last answer was, or its benchmark if it hasn't answered yet.
- **No data, show something else:** in Settings › Panel, click a reading and pick what takes its place while it has nothing to show. For example, CPU temp instead of Expert cache, for models that don't have one.
- **CPU temp:** Windows can't read it by itself. In Settings › Extensions, press Get beside CPU temperature: it adds PawnIO, a small signed driver, and Windows asks for administrator approval once. Without it, the temperature shows while MSI Afterburner (with CPU temperature ticked under Monitoring), HWiNFO (with Shared Memory Support on) or Core Temp runs. On Linux, just turn it on there.
- **Show the models' part:** in Settings › Panel. The VRAM, RAM, GPU shared and CPU load bars get two colors: blue for the models, grey for everything else.

## If something is slow
- **RAM or VRAM is red:** close other apps, or pick a smaller context.
- **Speed shows a percentage:** the model is slower than it is with a small context. Start a new chat, or lower the context in Settings › Models.
- **The first answer takes a while:** the model is loading.

# Installs
Settings › Installs lists a few models that suit most PCs, and says how each fits yours. Click **Get**: it's downloaded, set up and started.

- **The first one** also brings llama.cpp, the program that runs it.
- **Stop** keeps what's here. **Continue** goes on from there, also after a restart.
- **Where downloads go:** at the end of the page, with Change and Open folder.
- **Any other model:** paste a Hugging Face link, or type owner/model, and press Look. It needs GGUF files. Anyone can publish there, so pick makers you trust.
- **Bigger models** go through Strata, a separate program that shares them between the graphics card and RAM. It's installed the first time you pick one.

## If it doesn't work
- **Not enough space:** pick another folder under "Where downloads go". Strata keeps its models in its own folder.
- **Visual C++ runtime:** llama.cpp needs it. Install it from Microsoft with the button, then click Get again.
- **"Didn't match its published checksum":** the file arrived damaged and was deleted. Get it again.

# Connect apps
Most AI apps can use an "OpenAI-compatible" server. That's what the gateway is: one address for every model on this PC.

```
http://127.0.0.1:8090/v1
```

- **API key:** anything you like. It isn't checked.
- **Model:** pick one from the app's list. A name the tray doesn't know gets the model in use.
- **Copy the address:** More › Copy API address.

## Where to put it
- **Open WebUI:** Admin Settings › Connections › OpenAI API. If it runs in Docker, use `host.docker.internal` instead of `127.0.0.1`.
- **OpenCode:** Settings › Connections › Point OpenCode here.
- **SillyTavern:** Chat Completion › Custom (OpenAI-compatible).
- **Other apps:** look for "OpenAI-compatible", "custom endpoint" or "base URL".

## If an app won't connect
- **Nothing connects:** check that Model gateway is on in Settings › Extensions, and Keep offline is off in the More menu.
- **It only knows Ollama:** it should find your models by itself. If it asks for an address, give it `http://127.0.0.1:11434`. The switch is in Settings › Connections.
- **It gives up while a model loads:** press Load first, or raise the app's timeout.
- **It runs on another device:** turn on Network sharing in Settings › Extensions, then pick the devices in Settings › Connections.
- **It's a website:** websites are refused, so that no page you visit can use your models. Apps, browser extensions and pages served from this PC work. A page opened as a file can only look: serve it from `localhost`.

# Models
The small signs in Settings › Models show what each model can do: look at pictures, listen, use tools or think first.

## Context
Context is how much text the model can keep in mind. More takes more memory and can slow it down. Change it for the model in use in the panel: the gear, then Models. **All its settings** there has a slider, which also shows the memory it takes, and **Chat models** lists the others. They're all in the settings window too (Settings › Models, then click the model). 64K means 65,536 tokens: 1K is 1,024 here.

An app can load a chat model with more or less context than you set, if it fits. Your setting stays, and is used again once the model was unloaded. To not allow it, turn off **Apps can change a model's context** in Settings › Connections.

## Benchmark
On a model's page, Test speed measures it with a small context (8K) and keeps the result. Settings › Models › Test several does it for as many models as you tick. Each takes about a minute, and your own context comes back after.

From then on, hover over Speed to see how close an answer came to it. The tile turns amber when it falls well below, so you can see what a large context costs. To always show it, add Performance in Settings › Panel: as a percentage, or as speed against the benchmark.

## Folders, pins and names
- **Rename, pin, hide or move:** right-click a model in the list.
- **Sort the list:** above it in Settings › Models, by name, size, context or speed. The arrow turns the order around.
- **Where a model is:** click it in Settings › Models, then Open folder. QwkTray's own folder, with its settings and logs, opens from Settings › General.
- **Model folders:** Settings › Models can add the models of other apps, like Jan's. Press Scan after you add new files.
- **Basalt:** runs models in its own file format (`.basalt`). Download Basalt and set it up as its guide says, turn on Basalt models in Settings › Extensions, then choose its folder in Settings › Models and add a model file. It works with Basalt 0.11 and 0.12. Pick the build made for your graphics card; versions that need a model prepared by a program of their own don't work yet.
- **Profiles:** the same model, set another way, like with a shorter context. Press New profile on its page and give it a name. A llama.cpp or Basalt model's profile is an entry of its own in the list, which apps can pick; it uses the same file, so it takes no disk space. A Strata model's profiles are on its page, and in the menu when you right-click it in the panel's list.
- **Pictures and sound:** models that can read them have a switch on their page. Off saves memory, and the model then only reads text. Keep it in normal RAM frees the graphics memory instead, but reading a picture takes seconds longer.

# Sharing the GPU
Only so much fits on the graphics card, so models take turns.

- **Auto:** loads when an app asks, unloads when idle or when another model needs the room.
- **Keep loaded:** stays, unless a large model needs everything. (Voice and image models.)
- **Default:** your chat model for every day; only one can be it. Pick it at the top of Settings › Models. Other models still load when an app asks for them, and the default comes back once none was used for a while; you set how long. After you press Unload, it waits until a model is asked for again.
- **Manual:** only you can load it.

## What the default model does while no other is used
- **Ready:** it stays loaded and answers at once. It also loads when the tray starts.
- **Standby:** its server is on, but the model isn't in memory. The first request loads it. Only Strata models have this.
- **Offline:** nothing runs. The first request starts it.

On Standby or Offline it also goes back there after its own use, once it was idle for the time under "Unload when idle".

## When two apps want different models
An answer in progress is never cut off. The second app waits until the first has been quiet for a few seconds; you set how long in Settings › Connections. The panel shows who's waiting, and **Let it in** skips the wait.

Speech to text runs on the processor, so it never has to wait.

# Multi-device sharing
Experimental. Two PCs that both run QwkTray can work together. Each request runs whole, on one of them. A model is never split between them, so this doesn't make a model fit that's too big for both.

1. On both PCs, open Settings › Multi-device and pick **Default (Server/Client)** to share the work. For a PC that should only use the other one, pick **Client Only**.
2. On one, press **Show a code**. On the other, type that address and code, and press Pair.
3. Windows may ask whether QwkTray may use the network. Allow private networks. On Linux, open the port if you use a firewall.

- **Off:** everything runs on this PC, as if there were no other. The pairing is kept for later.
- **Pause:** on the panel, or in the tray icon's menu, except on Client Only. The other PC's answer stops at once, and a model that was only loaded for it is unloaded, so the whole card is yours. It stays paused until you press Resume.
- **Local network and Tailscale:** each can be turned off. With the local network off, the PCs only find each other over Tailscale.
- **Security:** the connection is encrypted, and only the paired PC gets in. It can run your models but not change anything. It doesn't learn which app asked.

## Default (Server/Client)
The PCs share the work. Each runs what the other one asks for, beside its own.

- **Who goes first:** with **This PC**, the other one gets the card only when nobody here used a model for a while, no app is waiting, no full-screen program runs and other programs leave enough memory. With **In turn**, its requests wait and run like those of any app here, and your default model makes room for them.
- **Server only:** what's asked on this PC runs on its own card, and the other PC can still use it.
- **Use the other PC:** with Server only off, your requests can also run there. You choose when: when it should be done sooner, only when this PC is busy, or always.
- **Keep the loaded model:** off at first. Turned on, a picture or speech that would unload a model on this PC is made on the other one, if that one can take it then. Voice and image models only the other PC has are listed here too. QwkChat needs a version newer than 0.1.5 for this.
- **Models it can use:** all of them, unless you pick. It isn't told about the ones you leave out. Once you pick some, models you add later aren't shared until you pick them too.
- **Same model on both:** it has to be the same file, with at least as much context there. Otherwise the request stays here. Models only the other PC has are listed as "Name (on PC)".

## Client Only
Sends every request to the other PC. No model loads on this PC unless you load it yourself, and apps see the other PC's models.

- **When the other PC is busy:** requests wait, or the app is told right away.
- **When it can't be reached:** the app is told, or requests run on this PC until it's back.

# Pictures and voice
- **Load one yourself:** click the model's name on the panel, then Voice, images. Each has a Load button. You rarely need it: apps load what they use.
- **Pictures:** Settings › Extensions › Add an image app connects ComfyUI, SwarmUI or an OpenAI-compatible app. Pick its start file, and the tray starts it when needed and closes it when idle.
- **Voice and speech to text:** each comes as a model pack in Settings › Extensions.
- An app you started yourself is never closed.

# Privacy and sharing
- Everything runs on this PC. The tray goes online only when you press a button for it: to get a model or the CPU temperature reading, or to check for updates. It sends nothing about you.
- The tray's log notes which app asked which model and when, never what was said.
- **Sharing:** off until you turn on Network sharing in Settings › Extensions, and then pick who may use it in Settings › Connections. Tailscale reaches only your own devices. The local network option has no password: anyone on your Wi-Fi could use your models, load and unload them, and open ComfyUI if you connected it.
- **Let apps see who else uses the models:** turn it off under Privacy, in Settings › Connections.
