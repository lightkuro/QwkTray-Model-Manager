# QwkTray's gateway, for app developers

One address on this PC for every model: `http://127.0.0.1:8090`. Name a model and the tray loads it, unloading others when
the GPU is full. Turn it on in Settings › Extensions. Nothing here is logged except time, path, model, app name and result.

## Models
| Call | What |
|---|---|
| `GET /v1/models` | Text models. `?all=1` adds voice, image and speech-to-text models (`kind`: `voice`, `image`, `hearing`), each with `loaded`, `busy`, `vram_gb`, `ram_gb`, `last_app`, `last_used_s` |
| `GET /x/info?model=<id>` | What a model can do, without loading it: `ctx`, `vision` (reads pictures), `audio` (hears sound; `null` when it can't be told), `thinking`, `sampling` |
| `POST /v1/chat/completions`, `/v1/completions`, `/v1/responses`, `/v1/embeddings`, `/v1/messages` | Text |
| `GET /v1/models/<id>` | One of them |
| `POST /v1/audio/speech` | Speech. JSON, or a form as the voice model takes it; name the model with `?model=breeze` then |
| `POST /v1/audio/transcriptions` | Speech to text. A form with `file`; `model` is one of kind `hearing` |
| `GET /v1/audio/voices` | Saved voices, each with its `model`. `?model=breeze` for one. Loads nothing |
| `POST /v1/images/generations` | Pictures: `prompt`, `size`, `n`, `seed`, `steps`, `guidance`, `negative_prompt`; `images` to change pictures |
| `/comfy/*` | ComfyUI itself, websocket included |

Unknown names are fine: a text request gets the model in use, `tts-1` the default voice model, `whisper-1` the first
speech-to-text model. OpenAI's stock voices (`alloy`...) mean "no voice given", unless the user saved one by that name.

Voice and speech-to-text servers take one request at a time. The gateway keeps yours in line, in order, so send them freely.
Speech-to-text models that run on the CPU (`vram_gb` 0) unload nothing and never wait for a turn.

## Say who you are
Send `X-App: My App` with each request. Without it, the tray uses your program's file name, which is a poor label for
scripts (`python`) and wrong for helpers. Use one name for all your requests: that's how the tray knows they're yours.

## Taking turns
Asking for the loaded model never waits, and an app never waits for itself. A request that would unload a model **another**
app is using, or used in the last 5 seconds (a setting), waits for its turn. Keep the connection open while you wait; close it
to give up.

**Working in steps?** Between an agent's steps its model looks unused, and another app may take the GPU. Say you're working:
- `POST /x/session` → `{"session": "…", "expires_in": 120}`
- `POST /x/session/<id>` every minute to keep it
- `DELETE /x/session/<id>` when you're done

It ends by itself if you stop renewing, your process ends, or you use no model for 10 minutes. Don't hold one while waiting
for a person: the user can always let another app in from the panel.

## Look before you load
- `GET /x/plan?model=<id>` → `would_unload` (each with `last_app`, `last_used_s`, `busy`), `waits_for` (apps in your way),
  `waits_at_most_s` (`null`: until they're done), or `can_load: false` with a `reason`
- `POST /x/load {"model": "…"}` loads the weights and returns when they're in memory. Add `"wait": false` to get `409` with the
  reason instead of waiting your turn.
- `POST /x/unload {"model": "…"}`
- `GET /x/queue` → who holds a session, who's waiting
- `GET /x/memory` → `vram` and `ram` (`used_gb`, `total_gb`, `free_gb`), and under `models` how much room is left for one

The user can turn off "Let apps see who else uses the models". Then `last_app` and `last_used_s` are `null`, `waits_for` says
`"another app"`, and `/x/queue` lists only your own entries. Don't rely on names being there.

A model set to Manual in the tray can't be loaded by apps, `/x/load` included.

## Pictures: progress and stopping
Pick an id and send it as `X-Job: <id>` (or `"job"` in the body) with `/v1/images/generations`. From another connection, with
the same app name:
- `GET /x/jobs/<id>` → `{"state": "waiting | drawing | done | failed | cancelled", "progress": 0.35, "step": 7, "steps": 20, "previews": 6}`
- `GET /x/jobs/<id>/preview` → the newest preview as `image/jpeg` or `image/png`, or `204` when there is none (ComfyUI only).
  `previews` counts them, so you can skip one you have. They're kept in memory only, and gone once the job is over.
- `DELETE /x/jobs/<id>` stops it

Closing the request stops the picture too. Without an id you get one back as `job` in the result.

## Which image app
Pictures come from ComfyUI, SwarmUI or an OpenAI-compatible app, whichever the user added (Settings › Extensions). Without a
`model` the default one is used. `"swarmui"` picks the app, `"swarmui:<model name>"` one of its models; `GET /v1/models?all=1`
lists them. The tray may have to start the image app first, which can take a minute (its very first start longer): keep your timeout long.
Only ComfyUI reports steps; for the others a job goes from `drawing` straight to `done`.

## Lighter pictures beside a chat model
A ComfyUI workflow can say what it takes, with a `_tray` entry at the top level of its file:
```json
{ "_tray": { "label": "Quick", "vram_gb": 4, "ram_gb": 3, "large": false }, "1": { "class_type": "…" } }
```
It's then listed as its own model, `comfyui:quick`, and runs beside a chat model when both fit. Ask for it with
`"model": "comfyui:quick"`. Workflows without the entry keep the image server's own estimate.

## Changing pictures
Add `"images"` to `/v1/images/generations`: 1 to 4 PNG, JPEG or WebP pictures, each as base64 or a `data:` address, with the
change as the `prompt`. Image models that can do it have `"takes_images": true` in `GET /v1/models?all=1`. ComfyUI only so far;
the other apps answer `400`.

The workflow marks where they go, in its Load Image nodes: `{{image}}`, and `{{image_2}}` to `{{image_4}}` if it takes more.
- The workflow you ask for is used if it takes pictures, otherwise the first in the folder that does.
- For pictures you don't send, their nodes and the inputs linked to them are left out, along with nodes that only passed them on.
- A workflow with `{{image}}` can't be used without a picture (`400`).

The tray puts the pictures in ComfyUI's temporary folder under a made-up name, and deletes them when the job is over.

## From a web page
Pages on this PC (`localhost`, `127.0.0.1`), browser extensions and desktop apps may call it: preflights are answered and the
usual `Access-Control-` headers sent. Websites get `403`, so that no page the user visits can use the models.
A page that doesn't say where it's from (`Origin: null`, as from a `file://` page or a sandboxed frame) may only read with `GET`:
serve it from `localhost` to do more.

The address asked for (the `Host` header) has to be this PC's: any IP address, a name without dots, or one ending in `.localhost`, `.local`,
`.internal`, `.lan`, `.home`, `.home.arpa` or `.ts.net`. Anything else gets `403`: it's how a website would get around the above. A proxy or
tunnel with a domain of its own should send `Host: localhost`.

## The speed test
While the user tests a model's speed, requests wait (about a minute). Nothing to handle.

## Ollama's API
Also there, under `/api/`, on the gateway's port and (a setting) on Ollama's own, 11434: `chat`, `generate`, `embed`,
`embeddings`, `tags`, `ps`, `show`, `version`. Models are listed as `name:latest`. Different from Ollama:
- A model runs with the context it has in the tray; `num_ctx` is ignored, and `show` tells the real one.
- `keep_alive` only counts with an empty request (`0` unloads, anything else loads). The tray decides the rest.
- An unknown model name gets the model in use, except in `show` and `pull` (404). Nothing can be pulled, created or deleted.
- `suffix` (filling in the middle) gets a 400.

## Small print
- It listens on `127.0.0.1` and `::1`, HTTP/1.1, one request per connection. Any API key is accepted.
- `/v1` left out of the address, or in it twice, is put right.

## Checking it's there
`GET /health` → `{"status": "ok", "gateway": "qwen-tray", "name": "QwkTray"}`. Check `gateway`: it stays the same for apps written
before the rename.
