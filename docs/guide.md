# Start here
QwkTray runs the AI models on this PC and shares them between your apps. It loads a model when an app asks for it, and frees the memory when it's idle.

## Use it in three steps
1. **Pick a model.** Click the model's name at the top of the panel.
2. **Press Start.** Or just use an app: the tray starts the model for it.
3. **Connect your apps.** Give each one this address, with any text as the API key:

```
{gateway}
```

## The panel
- **Load / Unload:** puts the model in memory, or frees it.
- **Stop:** shuts the model's server down.
- **Chat:** opens QwkChat.
- **Keep offline:** in the More menu. Nothing can start until you turn it off.

## If something is slow
- **RAM or VRAM is red:** close other apps, or pick a smaller context.
- **Speed shows a percentage:** the model is slower than it is with a small context. Start a new chat, or lower the context in Settings › Models.
- **The first answer takes a while:** the model is loading.

# Get a model
Settings › Get a model lists a few that suit most PCs, and says how each fits yours. Click **Get**: it's downloaded, set up and started.

- **The first one** also brings llama.cpp, the program that runs it.
- **Stop** keeps what's here. **Continue** goes on from there, also after a restart.
- **Any other model:** paste a Hugging Face link, or type owner/model, and press Look. It needs GGUF files. Anyone can publish there, so pick makers you trust.
- **Bigger models** go through Strata, a separate program that shares them between the graphics card and RAM. It's installed the first time you pick one.

## If it doesn't work
- **Not enough space:** pick another folder under "Where downloads go". Strata keeps its models in its own folder.
- **Visual C++ runtime:** llama.cpp needs it. Install it from Microsoft with the button, then click Get again.
- **"Didn't match its published checksum":** the file arrived damaged and was deleted. Get it again.

# Connect apps
Most AI apps can use an "OpenAI-compatible" server. That's what the gateway is: one address for every model on this PC.

```
{gateway}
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
- **It only knows Ollama:** it should find your models by itself. If it asks for an address, give it `http://127.0.0.1:11434`. The switch is in Settings › Connections.
- **It gives up while a model loads:** press Load first, or raise the app's timeout.
- **It runs on another device:** turn on sharing in Settings › Connections.
- **It's a website:** websites are refused, so that no page you visit can use your models. Apps, browser extensions and pages served from this PC work. A page opened as a file can only look: serve it from `localhost`.

# Models
The small signs in Settings › Models show what each model can do: look at pictures, listen, use tools or think first.

## Context
Context is how much text the model can keep in mind. More takes more memory and can slow it down. Change it on the panel's Settings › Models tab, or on the model's own page.

## Benchmark
On a model's page, Test speed measures it with a small context (8K) and keeps the result. Settings › Models › Test several does it for as many models as you tick. Each takes about a minute, and your own context comes back after.

From then on, hover over Speed to see how close an answer came to it. The tile turns amber when it falls well below, so you can see what a large context costs. To always show it, add Performance in Settings › Panel: as a percentage, or as speed against the benchmark.

## Folders, pins and names
- **Rename, pin, hide or move:** right-click a model in the list.
- **Model folders:** Settings › Models can add the models of other apps, like Jan's. Press Scan after you add new files.
- **Profiles:** the same model, set another way, like with a shorter context. Press New profile on its page and give it a name. A llama.cpp model's profile is an entry of its own in the list, which apps can pick; it uses the same file, so it takes no disk space. A Strata model's profiles are on its page, and in the menu when you right-click it in the panel's list.
- **Pictures and sound:** models that can read them have a switch on their page. Off saves memory, and the model then only reads text. Keep it in normal RAM frees the graphics memory instead, but reading a picture takes seconds longer.

# Sharing the GPU
Only so much fits on the graphics card, so models take turns.

- **Auto:** loads when an app asks, unloads when idle or when another model needs the room.
- **Keep loaded:** stays, unless a large model needs everything.
- **Manual:** only you can load it.

## When two apps want different models
An answer in progress is never cut off. The second app waits until the first has been quiet for a few seconds; you set how long in Settings › Connections. The panel shows who's waiting, and **Let it in** skips the wait.

Speech to text runs on the processor, so it never has to wait.

# Pictures and voice
- **Load one yourself:** click the model's name on the panel, then Voice, images. Each has a Load button. You rarely need it: apps load what they use.
- **Pictures:** Settings › Extensions › Add an image app connects ComfyUI, SwarmUI or an OpenAI-compatible app. Pick its start file, and the tray starts it when needed and closes it when idle.
- **Voice and speech to text:** each comes as a model pack in Settings › Extensions.
- An app you started yourself is never closed.

# Privacy and sharing
- Everything runs on this PC. The tray goes online only when you get a model: it asks Hugging Face and GitHub for the files, and sends nothing about you.
- The tray's log notes which app asked which model and when, never what was said.
- **Sharing:** off until you turn it on in Settings › Connections. Tailscale reaches only your own devices. The local network option has no password: anyone on your Wi-Fi could use your models.
- **Let apps see who else uses the models:** turn it off under Privacy, in Settings › Connections.
