# Industrial Kerf

Industrial Kerf is a native, agentic video editor. `kerf` opens the editor (a Rust app
drawn with GPUI) by default,
on the project last worked on when none is named;
pass `--terminal` for the project-scoped terminal agent. `kerf-mcp` is the
project-scoped MCP server and primary external-agent integration surface.
External Claude, Cursor, and Codex-like clients connect through `kerf-mcp`
using their own agent configuration; they do not need a provider API key
configured in Kerf.

## Architecture

`kerfd` is the only owner of project state, revisions, history, idempotency
receipts, proposals, and render jobs. The native editor, terminal agent, and
MCP server all reach a project through it, over the same project-scoped IPC
boundary, so no two of them can hold different versions of a project.

The canonical project is the `project.kerf` text document. Edits are edit scripts or typed
operations; agent proposals carry their script and the diff of the document
they would produce. Because the project is text, people share it through Git
and GitHub: a sync commits, merges, and pushes, and `project.kerf` merges by
the ids of what it holds.

Clients start `kerfd` on demand, one per project. The editor, the MCP server,
the terminal agent, and a running render hold it open; once they are all
gone and it has no media left to index, it exits after five seconds. A
one-shot command such as `kerf sync` holds nothing, so `kerfd` waits ten
minutes after the last request instead; `KERFD_IDLE_TIMEOUT`, in the
environment `kerfd` starts with, sets that wait in seconds, and `0` turns it
off. The next request starts it again.

`kerfd` writes its warnings, such as media it could not index, to
`.kerf-runtime.log` in the project folder, which keeps the newest one to two MiB;
`kerf` and `kerf-mcp` write theirs to stderr. `RUST_LOG` (`RUST_LOG=debug`) changes
what is written, warnings and errors otherwise; `kerfd` takes it from the
environment it starts with.

A crate's folder under `crates/` (`core`, `compute`, `engine`, `agent`) says
what it may depend on, and compute domains (`motion`, `vfx`, `color`) may not
depend on each other, so each can be rewritten alone;
`tools/kerf-layers` fails the tests otherwise. The crates of `agent` keep an
order among themselves there as well (`kerf-runtime` and the services first,
`kerf-bridge` last), while thin executable shells (`kerf`, `kerfd`, `kerf-mcp`,
`kerf-editor`) live under `apps/`.

Renders, previews, and playback all draw from the same document, with media
paths resolved against the project, and sound crossfades play across their cuts
on the clips' handles. A feature the picture or the sound cannot take is
reported with the clip it is on. Live playback runs a media clip's effects
on each picture, and asks for a rendered preview whenever a clip reads
other tracks or frames.

A shot a renderer or a video model makes comes in as media with the steps
that make it written under it in the document; each making is a take, and
the document says which one the media is. Kerf
ships no model: a person sets up what reaches theirs in
`~/.kerf/generation.json` (see [Generation](#generation)).

Kerf draws with its own renderer, in linear light, with core drawing and color
primitives carried from [FilmCraft](https://github.com/storytold/filmcraft) and
[EffectCraft](https://github.com/storytold/effectcraft) (MIT/Apache), for
renders, previews, and live playback. A frame is drawn on the GPU when every
part of it has a kernel there, and otherwise on the CPU, which stays the
reference; `KERF_GPU=0` keeps everything on the CPU. A card that only computes,
such as an AMD Instinct, has no graphics driver to be reached by: with its
vendor's OpenCL installed, Kerf draws on it through that, and `KERF_GPU=opencl`
asks for OpenCL on any machine. All visual effects and video transitions run
through the unified programmable kernel engine (`kernel.fx@1` and
`kernel.transition@1`), backed by an E-Graph-optimized SSA IR (`kerf-kernel`)
that compiles to CPU (`f32`), Forward-Mode AD (`Dual`), and OpenCL-safe WGSL
with a 7-operator basis (`map`, `blur`, `unsharp`, `bloom`, `bokeh`,
`sdf_outline`, `surface`) and 35 standard-library kernels (`optics.*`, `grade.*`,
`stylize.*`, `matte.*`, `transition.*`, and `surface.*` for `gen=mesh@1`). On
`gen=camera@1`, camera effects read 3D scene `depth`, `normal`, `velocity`, and
`ids` AOVs directly.
Media can carry transparency too (`alpha=true`, found from the
pixel format on import), which compositing keeps, and depth and color (`bits=10
color=rec2100-hlg`, found from its tags on import, or written by hand for log footage), which
drawing honors, with HDR and log tone mapped for an SDR picture.

Every editor action is declared once, in `kerf-bridge::registry`, with its shortcuts in
the Kerf, Premiere Pro, and Final Cut Pro keymaps and the reason it may be
unavailable, so the menus, the shortcuts, and the toolbar cannot disagree.

FFmpeg and ffprobe remain controlled native sidecars. Editing
playbooks are data in `skills/*/SKILL.md`.

## Build and run

```bash
cargo build --release -p kerfd --bin kerfd
cargo build --release -p kerf-editor --bin kerf-editor
cargo build --release -p kerf-cli --bin kerf
cargo build --release -p kerf-mcp --bin kerf-mcp
```

Building needs FFmpeg's development libraries (`libavcodec`, `libavformat`,
`libavfilter`, `libswscale`, `libswresample`) where `pkg-config` finds them, or
`FFMPEG_DIR` naming where they are; CI builds against FFmpeg 9 on every system. It
also needs libclang, which makes the bindings to them: `libclang-dev` on Debian and
Ubuntu, LLVM on Windows (`LIBCLANG_PATH` names its `bin`), and on macOS the Command
Line Tools have it.

The editor is one Rust binary, `kerf-editor` (`apps/kerf-editor`), drawn with
[GPUI](https://www.gpui.rs); it links `kerf-bridge` and FFmpeg as kerfd does,
and needs no toolkit. It is a member of the root Cargo workspace and builds into the
same `target`. On Linux GPUI builds against xkbcommon, xcb, Wayland,
fontconfig and freetype, and draws with Vulkan, and playback plays through ALSA; on
Debian and Ubuntu:

```bash
sudo apt install libclang-dev libasound2-dev \
    libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libxcb1-dev \
    libx11-xcb-dev libfontconfig-dev libfreetype-dev libvulkan1 mesa-vulkan-drivers
```

On macOS it draws with Metal, and builds with the Command Line Tools; Xcode is not
needed. On Windows it draws with DirectX 11, and a release build needs `fxc.exe` from a
Windows SDK ([apps/kerf-editor/README.md](apps/kerf-editor/README.md)).

Or build and install everything: `kerf`, `kerfd` and `kerf-mcp` to
`~/.local/bin` (`KERF_LOCAL_BIN` moves them), and the editor. On macOS the
editor is an app, `~/Applications/Industrial Kerf.app` (`KERF_LOCAL_APPS`
moves it), carrying `kerfd` beside it; it replaces an older install's app.
Elsewhere it is `~/.local/bin/kerf-editor`, with its fonts' licences in
`~/.local/lib/kerf` (`KERF_LOCAL_LIB`). The install does not refer back to
the checkout, so cleaning `target` is safe; FFmpeg still comes from the
system:

```bash
scripts/install-kerf-local.sh        # or: cli, editor
```

Open the editor. Without a project it shows the project launcher, where
you make a project from a template or a preset, clone one from GitHub, or
open a recent one; `--dir` (or `KERF_PROJECT_DIR`) opens a project directly:

```bash
target/release/kerf
target/release/kerf --dir ./my-project
```

`kerf` finds the editor beside itself, then on macOS in the installed app,
then in `target/debug` and `target/release`; run from the checkout, it tries
the checkout's build before the app. `KERF_EDITOR_BIN` overrides it. It finds
`kerfd` beside itself or in `target`. `cargo run -p kerf-editor -- [project]`
runs the debug editor directly, with kerfd from `KERFD_BIN`.

The editor is dark only (one graphite ramp and one blue accent) and fills the
screen edge to edge. It
shows a 16:9 picture in a laptop's frame and 9:16, 1:1 and 4:5 in a phone's
frame, and keeps each conversation with Kerf beside the
project, with what Kerf did in it. On macOS it opens
`kerf://<project>/rev<N>@HH:MM:SS:FF` links. See
[the editor's README](apps/kerf-editor/README.md).

Make a project and share it from a terminal:

```bash
target/release/kerf new "My Film" --location ~/Movies --vertical --github
target/release/kerf sync --dir ~/Movies/"My Film"
```

Run the terminal workflow:

```bash
target/release/kerf --terminal --dir ./my-project video.mp4
target/release/kerf --terminal --dir ./my-project -p "trim the first clip to two seconds"
target/release/kerf --terminal --dir ./my-project --skills
target/release/kerf --terminal --dir ./my-project --generate-docs
target/release/kerf --terminal --dir ./my-project --mcp
target/release/kerf --terminal --dir ./my-project --mcp-tools -p "use the connected research tool"
```

In editor mode, `kerf` imports a local media file before opening the
native window; in a project with a `media/` folder, or a shared one, the
file is copied into `media/` first, as the editor's import does. A relative
path to the file is read from the current directory, even where `--dir` names
a project elsewhere. With `--terminal` it imports the file and starts the terminal agent; with no API
key it imports the file, says no agent session started, and exits 0 (with
`-p` and no key it fails, since the instruction was not carried out). `kerf`
does not download a URL: download it first and pass the file. The terminal
workflow, `kerf preset`, `kerf sync`,
and a media import use the current directory unless `--dir` or
`KERF_PROJECT_DIR` names a project. So do `kerf load`, which takes a
`project.kerf` changed outside Kerf as the project, `kerf proposals`,
`kerf accept` and `kerf reject`, which answer what an agent proposed,
`kerf make` and `kerf takes`, and `kerf export`,
which writes a sequence for another editor ([Interchange](#interchange)). The editor's Kerf Assistant (the chat beside the picture) uses the same provider
configuration as the terminal agent. `--kerfd PATH` selects an explicit
daemon; the `KERFD_BIN` environment variable does the same.

For a program rather than a person: `kerf contract` prints, as one line of
JSON, the version of `kerf` and of what it speaks (its commands' output, kerfd's
protocol, MCP, the generation API, Posterior v2 (`posterior`), the world schemas, and
by name the `features` a program may look for), and `kerf contract kernel`
the programmable kernel surface as the catalog says it (`--python` writes it as
the module the Python SDK builds `kerf.kernel` from);
`kerf proposals`, `kerf accept` and
`kerf reject` print JSON with `--json`; and `--errors json` on any command
writes a failure as one last line of stderr, `{"error": {"code", "message"}}`,
where `code` is kerfd's own (`RUNTIME_UNAVAILABLE`, `REVISION_CONFLICT`, ...),
a tool's own, `USAGE` for a command line that does not read (exit 2), or
`FAILED`, and `unreachable` is true where kerfd could not be started or
reached. The Python package reads these and nothing a person is shown.

For a window or a program that holds a project as the editor does:
`kerf-bridge --dir <project>` (`cargo build -p kerf-bridge`; the folder must
be there) serves the editor's own commands and events as lines of JSON on
stdin and stdout. Its first line says what it speaks,
`{"hello": {"wire": 1, "kerf": "..."}}`, which `kerf-bridge --wire` prints
alone; then `{"command": {...}}` lines go in (with an `id` of the sender's, if
it wants what is said of that line named) and `{"seq": n, "event": {...}}`
lines come out, numbered from 1. A command that gave an `id` is acknowledged
with `{"taken": {"id", "line"}}` once it is the bridge's to do; one sent while
a queue is full waits for room, those after it behind it, except what stops
or moves what is running (`abort`, `seek`, `play`, `pause`, ...), which is
taken as it is read. A line the bridge does not take is answered
`{"error": {"code", "message", "line", "id"}}`: `UNREADABLE` for one that is
no command, `INVALID` for a command that cannot be taken as it is, `BUSY` for
one that cannot be taken now (an agent turn while one runs), `FULL` for one
there was no room for in half a minute, `GONE` when what would do it has
stopped. A program may send `{"hello": {"wire": n}}` itself: one of another
version ends the bridge with `WIRE_MISMATCH`. A command is answered by the
events that follow it, and the bridge ends when its input does without
waiting for them, so keep the input open until what you waited for has come.
`fixtures/protocol/bridge-v1`
holds every command and event of version 1. Frames are not on this wire:
`kerf frame` and `kerf render` draw them.

`--mcp` lists the native catalog and any servers configured in
`~/.kerf/mcp.json` or `<project>/.kerf/mcp.json`. `--mcp-tools` (or
`KERF_ENABLE_MCP=1`) attaches those inbound stdio servers through `mcp_search`,
`mcp_describe`, and `mcp_call`; configured tool allowlists are enforced.
The editor's Settings tab can enable the same attachment for its Chat,
edit the project config, or import a Cursor config. `KERF_ENABLE_MCP=1` remains
available as an environment fallback. The editor remains a presentation layer:
what it does goes through `kerf-bridge` to `kerfd`.

## Agents

Native editing presets are exported from **File → Export Editing Preset…**
as one `.kerfpreset` file containing media slots, `.kerf` editing code, and
the project's own looks it uses.
**File → Import Editing Preset…** binds new media and stages the same pattern
as a proposal. A project's `presets/` folder is its preset library, shared with
the project's repository.

Agents edit the same `.kerf` document people do. Their context is the language
reference, generated from the feature catalog, and the current document,
annotated with each clip's end and source out. An agent's instructions hold the
reference's short form: the edit script grammar, the clip properties, and the
core effects, transitions, and generators, with the rest of the catalog counted
by category. The whole reference, each tool's manual, and each skill's guidance
are read when the work needs them, so what every request starts with stays
short. The built-in agent reads the
document again before every model request, so it always sees the current
revision and the state of its proposal. There is no tool discovery; five
tools cover the work:

| Tool | Purpose |
|---|---|
| `look` | No arguments: the annotated document and proposal state, `toMake`, the media that have yet to be made from their steps or whose steps read something that changed since, by name, `cast` and `styles`, who and what the project's shots show and how they look, `brand`, its colors, fonts, and words, and `models`, the models a recipe can ask, each with what it takes (the size and rate of its guide, its longest shot, the files it reads). `media`: that media's index, and the takes its recipe has made — where it is used, scene cuts, pauses, loudest moments, sound onsets, and tempo, and with `transcript: true` what is said (`words: true` times each word). `sheet: N`: a contact sheet of N frames over `from`–`to`, of `media` or the sequence, as one image. `at`: up to eight full-size frames — source frames of `media`, or program frames of the sequence (optional `pass` for G-buffers `clay`/`depth`/`relative`/`normals`/`motion`/`ids`). `transcript: true` without `media`: what the sequence says as it plays. `cuts: true`: whether each cut of the sequence's sound is in a pause or goes through a word or a sound, by each media's own levels, and the pauses and repeated words it still plays. `scopes: true` with `at`: what scopes read there, as numbers, for grading by measuring. `flicker`: physics-grounded temporal stability (Watson TCSF flicker, Lagrangian global/local shimmer, cuts, excursions). `matchSensor`: L5 optical PSF and Poisson–Gaussian sensor grain matching (`kernel.fx@1` `op=blur`/`unsharp` and `stdlib="grade.film_grain"`). `track`: follow a point, surface, object, or camera over `from`–`to`, with a line to make a clip follow it; `trackCamera`: zero-model GRIC SO(3)/SE(3) moving-camera tracker; `fit`: Reynolds-Transport boundary-integral 7-DoF/4D rigid adjoint fitting. `sequence` picks a sequence other than the first. `proposal`: the same, as a pending proposal would make the project. `effects`: the catalog entries for a look or moment ("neon glow", "zoom hit"), best first, each with when to use it; `effect`: one entry's parameters; `skill`/`help`: on-demand editorial playbooks and tool manuals. |
| `edit` | Run an edit script. It becomes a proposal, returned with the document diff, check findings, and a before/after preview: the frames either side of each cut it made or moved, the middle of a clip it changed in place, and the frame that shows most of a title, shape, particles or solid it added or changed. `extend` runs the script on top of a pending proposal and makes the two one proposal; `revise` replaces it; `forward`, alone, brings a proposal the project changed under onto the project as it is, as its next version, or is refused by the name of the clip that changed. |
| `render` | Render the sequence (or another `sequence`), or `from`–`to`, as a draft or full-quality file — of the project, or of a pending `proposal`; `job` reads progress, `cancel` stops it; `handoff` exports `.otio`/`.fcpxml`; `bundle` writes a lossless `.kpb` multi-pass G-buffer bundle. |
| `make` | Run the recipe steps (`render`, `generate`, `join`) under a media to produce a new take; `wait` blocks until finished, `job`/`cancel` inspect or stop it; `preview` (`auto` mode) runs a synchronous neural lookdev preview (`POST /v1/preview`). |
| `run` | Run a Python authoring script with the `kerf` SDK (`sdk/python/kerf`: `Scene3D` for procedural `.glb` scenes, `World` for authored 4D scenes, `Project.stage_proposal()` for timeline changes as a proposal, `Project.submit()` for one `tx` transaction of them and `tx` ops, `Project.observe()` to read the project as kerfd holds it). The source is kept as `scripts/<name>.py` and run in the project folder; the answer has its exit status, the end of what it printed, and the files it wrote. A script is a program run as the person, so it runs only in `auto`; otherwise it is saved and the person is asked. `kerf run <script.py>` runs one from a terminal. The SDK is carried in the program, so an installed Kerf needs only Python 3 (with NumPy and Pillow for textures made from images and for frame masks and crops, and NumPy for a video's motion layers); `KERF_PYTHON_SDK` names another copy. The SDK asks its commands of one `kerf` that stays for as long as the script runs (`kerf worker`) and ends with it, in place of starting one for each; `KERF_WORKER=0` starts one for each. |

An edit's check findings include what an editor would catch, as warnings:
black stretches with nothing on screen, picture that leaves the frame's
edges black, flash frames shorter than three frames (a clip that short, or
a shot that shows for that long between an overlay and a cut), and sound
cut inside a word (known from transcripts of that media already made;
nothing is transcribed for the check). In a project with a `brand.kerfbrand`, a title in a font or a color
the brand has not, and a title or a caption that says a word it avoids, are
said as information.

Times are timecode (`01:00:04:12`), frames (`96f`), or seconds (`4.5s`):
media positions with `media`, sequence positions otherwise. The project
changes only when a person accepts a proposal. In the editor, Kerf is asked
about the selection (⌘J): the request carries the clip or range it is about,
and the proposal shows on the timeline to accept or reject in place.

Edit scripts can place by anchor instead of timecode (`at=end`,
`at=c3.end`, `to=c3.start-6f`, a marker's id such as `at=beat1+2f`, or
`at=c3@00:00:07:29` for where `c3` plays that time of its media), trim to
a source position
(`trim c1 out src=00:00:07:29`, such as a word's time), and caption what a
clip says with `captions c1 on=S1 [words=<n>]`, which uses a transcript of
its media made earlier and stages the caption lines it becomes.

A clip can follow another. `attach t1 to=c3` leaves the title `t1` where it
is, and from then on it moves when `c3` does (a move, a slide, a ripple edit
before it), while a ripple edit passes under it without cutting or moving
it: music attached to a scene's first clip stays whole as the shots over it
come and go. The document writes such a clip by the one it follows,
`at=c3.start+12f`, so its line changes only when it is itself moved.
`detach t1` lets go. A trim, roll, slip, or change of speed of `c3` leaves
`t1` where it is; where `c3` is cut in two it follows the part under its
start, and with `c3` removed the clip in its place, though a ripple delete of
`c3` takes `t1` out with it when it was wholly over it. In the editor a clip's
menu has Attach to Its Shot, its shot being the clip of the first video track
where it starts, and Detach; a line joins a follower to the clip it follows,
and while a clip is dragged what it would take along moves with it.

`kerf index <media>` prints that index for any file, with no project: one line
of JSON with its `cuts`, `pauses` (each a start and an end), `onsets`, `beats`,
`kicks` and `snares` in seconds, its `peaks` (`at`, `level`), its `tempo`
(`bpm`, `first`, `confidence`, or null with no steady one), its `duration` and
its `rate` in frames a second (null with no picture), and with
`--flash-luma <0-255>` the frames that are that bright all over (`flashes`).
What it derives is kept in the project's cache with `--dir`, else in Kerf's
own, which `kerf cache clean` empties.
The Python package's `analyze_video_beats_and_cuts` is this command.

`kerf picture <spec.json>` works on one picture, with no project, as the spec's
`op` asks: `mask` writes what is not the colour of the picture's border,
`resize` a picture, depth or mask at another size, and `crop` what a mask
covers of a picture, fitted in a square.
Pictures go in and come out as raw bytes in files the spec names, from the
spec's own folder. The Python package's `extract_foreground_mask` and
`extract_instance_crop` are this command.

When media is imported, `kerfd` indexes it in the background — one FFmpeg
pass for scene cuts and a loudness envelope, a hundredth of a second at a
time, from which pauses, loudest moments, onsets, and tempo are found and
which is kept, so that a cut can be placed and checked by the sound itself —
and makes a proxy at most 960 pixels
wide for pictures wider than that. Draft renders and frames up to that width
use the proxy when it is ready; full renders and program frames use the
original. An edit's before-and-after preview uses a media's proxy where none
of its clips is shown there larger than the proxy or under an effect or
transition that may grow it, and the original elsewhere, so that an edit to
4K footage comes back about as quickly as one to HD. Indexes and proxies are
cached in `.kerf/cache/derived`.

Transcripts come from local `whisper.cpp` (`KERF_WHISPER_BIN` and
`KERF_WHISPER_MODEL`, described below); media is never uploaded. Scene cuts
and pauses are cached with the media's other derivatives in
`.kerf/cache/derived`.

Skills hold what the tools do not say: editorial guidance — what makes a
good short, how a meme lands — and, for work done in steps, the order to
take them in and what to read back after each. Three are for footage of
someone talking: `speech-cleanup` takes out phrases said and taken again,
doubled words and fillers, and long pauses; `target-length` brings an edit
down to a length you name, pauses first and whole sentences last; and
`wait-speedup` plays the waits of a screen recording fast where the screen
shows something going on, and cuts them where it does not. `proxy-scene` is
for a shot that follows a reference video in 3D: the agent measures the
reference (its camera, cuts, horizon, mattes, and color), authors a 3D scene,
compares the scene's passes with the measurements until they agree, and has a
model make the pixels. Kerf does not take depth or geometry out of footage to
use as the picture: a measurement is a target to fit. Bundled skills
are compiled into `kerf-skills`; user (`~/.kerf/skills`) and project
(`.kerf/skills`) skills override them by name. An agent's instructions
list the skills, sixteen at most, each by its name and what it is for; the
agent reads a skill's guidance before the work it fits, with `look` and
`skill`, or as the resource `kerf://skill/<name>`. `kerf --skills` lists them.

The built-in agent keeps its whole transcript and sends it to the provider
append-only, so the system prompt and everything already sent stay the same
from request to request: the prompt cache holds, and the signatures on a
model's thinking blocks stay valid. The project document and proposal state
are added to the conversation as a new message whenever they change, not
rewritten into the system prompt. Anthropic requests mark the system prompt
and the latest message for prompt caching and send thinking blocks back
unchanged.

When the transcript outgrows the input allowance, it is compacted once:
tool results before the latest exchange become `session.read` references
(frames and previews included), earlier project snapshots become notes, the
current project is added again, and earlier thinking is left out. User
requests stay whole. From there the transcript grows append-only again.
`session.read` retrieves a message, a tool result's JSON pointer, or one
archived image. A single tool result whose text is too long is archived
when it arrives, keeping its frames and previews. This is deterministic
context reduction, not an LLM-generated summary.

`KERF_AGENT_INPUT_BUDGET` controls the input allowance (default 196608 units).
The allowance conservatively charges text by UTF-8 bytes plus overhead and
reserves 4096 units per image; it is not an exact vendor token count. Choose
an allowance below the selected model's context window, leaving room for
output and reasoning. A context-limit response causes one retry with half
the allowance, or, where the system prompt and the tools would leave the
conversation under 8192 units of that half, with half of what the allowance
has above them; a provider that refuses earlier thinking blocks causes
one retry without them. Neither re-executes tools. A user request or fixed
catalog that cannot fit produces an explicit error instead of silent
truncation.

Inbound MCP transport limits each message to 4 MiB. On Unix, it times out
after 30 seconds (`KERF_MCP_TIMEOUT_MS` overrides it) and running calls observe
the agent's cancellation flag. A cancelled external operation
may have already taken effect; verify its state before retrying it.

The bridge's tests drive a real kerfd as the editor does: starting it beside
another client, renders and playback through the protocol, makings, and two
editors sharing a project:

```bash
cargo test -p kerf-bridge
```

## Kerf's hosted model and optional embedded-agent providers

The editor is free. Kerf's hosted model is the paid tier: Settings →
AI signs in to it, and the service meters requests and enforces plans. It is
not deployed yet; `KERF_CLOUD_URL` points the editor at a service. Until then, use
your own key under Settings → Advanced, as described below.

Provider APIs are optional and only power Kerf's embedded assistant (and its
terminal agent workflow). They are not required for external agents using
`kerf-mcp` or for native editing.

| Provider | Key | Transports |
|---|---|---|
| Anthropic | `ANTHROPIC_API_KEY` | Messages SSE |
| OpenAI | `OPENAI_API_KEY` | Chat Completions or Responses |

Provider selection uses `--provider`, then the configured key. Models and
OpenAI-compatible endpoints can be set with CLI flags or `~/.kerf/config.json`.
Keep credentials outside project directories and never commit them.

```bash
export OPENAI_API_KEY=...
export OPENAI_BASE_URL=https://openrouter.ai/api/v1
target/release/kerf --provider openai --model anthropic/claude-sonnet-4 \
  --dir ./my-project -p "make a short vertical preview"
```

Responses mode and reasoning effort are selected with `--api-mode responses`
and `--reasoning-effort low|medium|high|...`. With Anthropic, the default
model is `claude-opus-5-5`, and `--reasoning-effort` sets its effort
(`none` and `minimal` ask for `low`).

## Generation

A `generate` step asks a model for a file through a provider the person sets
up in `~/.kerf/generation.json` (`KERF_GENERATION` names another file), as
Settings → Generation writes it: a server that speaks the Kerf generation API,
reached with an API key, or a program on their own computer.

```json
{ "providers": {
    "pod":    { "url": "https://example.trycloudflare.com" },
    "previs": { "run": ["vork", "render", "{ref}", "--out", "{out}"],
                "takes": { "reads": ["ref"] } } } }
```

A server says which models it reaches; Kerf keeps that list in its cache
folder (`KERF_GENERATION_CACHE`, `off` for none) so its models are known while
it cannot be reached. Its key is kept in the system keychain as
`generation/<provider>`, else read from `KERF_GENERATION_KEY`; the file holds
no key. A program is one model by its provider's name, handed the request's
file (`{request}`) or its parts (`{out}`, `{prompt}`, `{guide}`, …). A model
is named by its name alone, or as `<provider>/<model>` where two providers
reach one by the same name. Settings → Generation's Check Connection asks a
server for its models.

A model says what it reads (`takes.reads`, or each model a server lists):
`guide`, `first`, `last`, `ref`, `signal`, `moves`, `regions`, and
`guide_<name>` for a guide beside the first. A pass Kerf draws goes under its
own name (`guide_depth`, `guide_relative`, `guide_normals`, `guide_motion`,
`guide_ids`, `guide_clay`, `guide_picture`), as its `pass=` draws it. A preview
draws each pass its model reads beside the guide's own (motion only for a clip),
as files of their own, or inside one `.kpb` where the model reads
`guide_bundle`, whose `clay` is the guide. A server's model that names something
this Kerf never hands is still listed, so a newer server works with an older
Kerf; a program's `takes` that does is refused as a slip. A preview sets what
it asks for speed (`steps`, `warm_start`, `decode`, `session`, …) only where
the model's `more` names it, or a program's command has a blank for it; what a
line or the agent sets is sent as it is said. An older Kerf's `~/.kerf/models.json` is read no more:
its entries go under `providers`.

A server whose entry says `"protocol": "posterior-v2"` is a real-time render
model's, spoken to in Posterior v2 with the same key, and lists no models of
the generation API:

```json
{ "providers": { "live": { "url": "http://127.0.0.1:8190", "protocol": "posterior-v2" } } }
```

The editor writes the same entry: Settings ▸ Generation, with **Render model** on.

```bash
kerf posterior contract           # the protocol as this kerf speaks it, as JSON
kerf posterior check              # what the server serves, and where it reads a tensor differently
kerf posterior probe              # a small scene with a cut through it, every observed pixel checked
kerf posterior inspect shot.kpb2  # a .kpb2 file's tensors, hashes and holdout checked
kerf posterior inspect --verify shot.kpb2   # also: each frame keeps what it observes
kerf posterior pack shot.kerf --frames 0..48 --scale 0.5 -o shot.kpb2   # frames as training data
kerf posterior pack shot.kerf --holdout anchors=near2,seed=7,exposure=0.75 -o held.kpb2
kerf posterior stream shot.kerf --frames 0..48,12..24 --chunk 4 -o made.kpb2   # live, as a playhead asks
```

`kerf posterior stream` sends the frames a playhead asks for, in order (a
comma between ranges is a seek), through one session, each packet the same
as `pack` writes for that frame. A frame goes as a `seek` wherever the model
cannot follow on from the one before: the first, after a jump, after a frame
it dropped. Bytes repeated across frames are sent inline until they have cost
a round trip (64 KiB), then uploaded once as a slab and named after. Every
frame asked for comes back in its place, made or dropped with the reason; the
frames made are written to `-o`.

An agent asks the same of `produce`: `export_kpb` with `kpb2` writes what `pack`
writes, with the same settings and checks, to a `.kpb2` path inside the project;
with `kpb2.live` it streams, as `stream` does, at most 33 frames, as a preview
does, only in `auto` and counted against its `previews`.

`--provider <name>` picks one where there are several. `services/kerf-gen`
serves Posterior v2 under `/v2` beside its generation API, with a reference
model, `kerf-reference`; `kerf_gen.kpb2.Kpb2Dataset` reads `.kpb2` training
files through a memory map, and of a held-out file only its target frames
unless asked for every frame (`targets_only=False`).

`kerf posterior pack` needs no provider, key or network. It writes the
engine's own numbers: the scene's light, its meshes as lit in linear light
with nothing flat, no title, grade or camera effect over them, and no gamma,
clamp or tone map; and, per pixel, the surface the camera sees. A document's
world is in frame heights and the catalog's lengths are metres, so lengths are
multiplied by `--metres-per-frame-height` (1 unless said), which the file
records. Where a pixel sees no surface, `depth` is `+inf`, `entity_id` 0, and
the places, normals and motion NaN; a mesh's `entity_id` is a hash of its clip's
id, the same whatever else the document holds. With `--holdout`, each target
frame's observations (`footage_rgb`, `obs_source_frame`) are only what other
frames saw of it, reprojected through each mesh's own motion and checked
against their depth; `target_rgb` is the frame's own light, and pixels no other
frame saw are left unobserved. With listed anchors (`anchors=0+8+16`) each
target is observed from the `nearest=2` of them, and each frame's Stream C says
whether it is a `target` or an `anchor`. The file is written beside `-o` and
takes its name when whole, so a failed pack leaves what was there.

`services/kerf-gen` is Kerf's own server: the standard library's HTTP server,
one request at a time on one GPU, with keys kept as their SHA-256 alone. It
needs Python 3.10 or newer, and FFmpeg for its test model:

```bash
services/kerf-gen/kerf-gen key add --data ~/kerf-gen --name laptop   # prints the key, once
services/kerf-gen/kerf-gen serve --data ~/kerf-gen --listen 127.0.0.1:8190 --model fake
```

`--model fake` answers with its guide, or a test picture, and needs no GPU;
its tests run with `python3 -m unittest discover -s services/kerf-gen -t services/kerf-gen`.

`--model wan-vace` is Wan 2.1 VACE 1.3B (832x480, 16 frames a second, up to
5 s), which follows a guide Kerf draws (its depth, its ids, its picture), from
a first frame or like reference pictures; a step can set `steps=`,
`guidance=`, `strength=` and `negative=`. It needs a GPU, and PyTorch,
diffusers and transformers in the Python that runs the server. Its weights are
the single files Wan is published as, `wan2.1_vace_1.3B_fp16.safetensors`,
`umt5_xxl_fp16.safetensors` and `wan_2.1_vae.safetensors`, in
`KERF_GEN_WAN_VACE` (`/workspace/models/wan-vace-1.3b` by default), with
diffusers' configs and tokenizer from `Wan-AI/Wan2.1-VACE-1.3B-diffusers` in
`diffusers/` beside them (`*.json`, `*.txt` and `tokenizer/`). It loads before
the server listens, and makes a 5 s shot in about five minutes on one MI250 GCD.

To reach it from another computer, put a tunnel in front of it, such as
`cloudflared tunnel --url http://127.0.0.1:8190`, and give Settings → Generation
the tunnel's address and a key from `kerf-gen key add`. A quick tunnel's
address changes each time it starts.

## MCP

`kerf-mcp` speaks JSON-RPC MCP over stdin/stdout. Diagnostics go to stderr and
all project mutations go through `kerfd`.

Generate a generic MCP client configuration, then copy the JSON into your
external client's MCP settings:

```bash
target/release/kerf-mcp --dir ./my-project --print-config
```

`--print-config` prints pretty JSON with the absolute path of the running
`kerf-mcp` executable and an absolute project path. Relative project paths are
resolved against the current working directory; the project need not exist.
This mode exits without starting `kerfd` or changing the project.
`KERF_PROJECT_DIR` supplies the default project path when `--dir` is omitted.

To run the stdio server directly:

```bash
target/release/kerf-mcp --dir ./my-project
```

Keep `kerfd` beside `kerf-mcp`, put it on `PATH`, or set `KERFD_BIN` in the client
process environment. The generated configuration has this shape:

```json
{
  "mcpServers": {
    "kerf": {
      "command": "/absolute/path/to/target/release/kerf-mcp",
      "args": ["--dir", "/absolute/path/to/my-project"]
    }
  }
}
```

`kerf-mcp` serves the agent tools above — `look`, `edit`, `render`, `make`, and `run`.
The server instructions carry the short form of the language reference and the
list of skills; `look` with no arguments, or the resource `kerf://document`,
returns the annotated document, and `kerf://reference` the whole reference.
`kerf://skill/<name>` is a skill's guidance and `kerf://manual/<topic>` a
tool's manual, as `look` with `skill` or `help` returns them. Frames and previews
arrive as MCP image content, as JPEG, and the frames of a `make` preview as PNG.
An `edit` from an external client is a proposal
like any other: the project and revision stay unchanged until a person
accepts it in the editor. `KERF_MCP_NAMESPACE` prefixes the tool names (for
example `kerf.look`).

Local transcription is optional and never uploads media. Install a
`whisper.cpp` `whisper-cli` binary and configure a local GGML model before
using `look` with `transcript: true`:

```bash
export KERF_WHISPER_BIN=/absolute/path/to/whisper-cli
export KERF_WHISPER_MODEL=/absolute/path/to/ggml-base.bin
target/debug/kerf-engine probe listen input.mp4 --start 12 --duration 30 --project-dir ./my-project
```

Set `KERF_WHISPER_CPP_VERSION` and `KERF_WHISPER_MODEL_VERSION` when packaging
or pinning sidecar/model versions.

`kerf --generate-docs` writes deterministic, machine-owned protocol, tool,
skill, and current-project summary files under
`.kerf/docs/generated/`. Keep editorial guidance in
`.kerf/docs/conventions.md`; the generator never overwrites it or a root
`AGENTS.md`. If a root pointer is useful, pass the explicit
`--add-agents-pointer` opt-in; it appends an idempotent pointer without
replacing existing instructions. The project summary lists the sequences
and media of the current document and cannot change project state.

## Interchange

A sequence goes to another editor as a timeline file, written by Kerf itself
with nothing else to install:

```bash
kerf export cut.otio      # OpenTimelineIO: DaVinci Resolve, Premiere Pro
kerf export cut.fcpxml    # Final Cut Pro XML 1.9: Final Cut Pro, DaVinci Resolve
```

`--sequence <id>` picks a sequence other than the first and `--format`
names the format for a file whose extension does not. An agent does the
same with `render` and `handoff` (`otio` or `fcpxml`), into the project's
`deliveries/` folder. Either way the answer lists what the file does not
carry, so nothing is left out without a word: clips that play no media
file (titles, generators, nested sequences) arrive as gaps; captions, clip
properties, masks, effects, links and the mix are not written; a speed
ramp is written as its speed overall and reverse as forward; a transition
that is no dissolve arrives as one.

| | `.otio` | `.fcpxml` |
|---|---|---|
| Opens in | DaVinci Resolve; Premiere Pro, which takes OpenTimelineIO in its recent releases and no FCPXML | Final Cut Pro; DaVinci Resolve (17.4 and later read version 1.9) |
| Tracks | As they are | None in the format: the first video track is the primary storyline, the rest connected clips in lanes |
| Track lock and mute | Neither | No lock; a muted sound track's clips are written disabled |
| Frame size | Not in the format (kept for Kerf's own reading) | Carried |
| Drop-frame timecode | Not in the format (kept for Kerf's own reading) | Carried |
| Transitions | Each as a dissolve | On the first video track, as a cross dissolve; elsewhere a cut |
| Speed | One forward speed a clip (`LinearTimeWarp`) | One forward speed a clip (`timeMap`) |
| Markers | With their colors and notes | With their notes, without colors |
| Read back by Kerf | Yes | No |

Neither file has been opened in those editors yet: the `.otio` is checked
against OpenTimelineIO 0.18.1 itself, which reads it as the timeline
written and holds it equal to the one its own writer makes, and the
`.fcpxml` against Apple's DTD for version 1.9 and the format's rules
(`crates/core/kerf-interchange/tests`). Treat a first import as a check, and
read the list.

Kerf writes no other OpenTimelineIO format (`otioz`, or an adapter plugin's)
and runs no Python. The check against OpenTimelineIO itself runs in the tests,
through `crates/core/kerf-interchange/tests/interchange/otio_bridge.py`, with
a Python that has `opentimelineio` (`KERF_OTIO_PYTHON`, else `python3`);
without one, that check is skipped.

## Verification

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --no-deps -- -D warnings
cargo test --workspace
```

CI runs these on Linux, and also runs the workspace's clippy on Windows, for code only
Windows compiles: a clean run on Linux or macOS can still meet a warning there. The
Rust release is the one `rust-toolchain.toml` names, which rustup installs on first use.

The Python SDK (`sdk/python/kerf`) and `services/kerf-gen` have tests of their own. CI runs
them on Linux against the `kerf` and `kerfd` the workspace's tests built, in a Python
with NumPy, Pillow and PyTorch (without one of them, the tests that need it skip), and
runs `sdk/python/tests/test_glb.py` once more in a Python with nothing installed, which
`sdk/python/kerf/glb.py` has to run on (it needs the `kerf` program, which puts the scene
together, and nothing else):

```bash
KERF_BIN="$PWD/target/debug/kerf" KERFD_BIN="$PWD/target/debug/kerfd" python3 -m unittest discover -s sdk/python/tests -t sdk/python
python3 -m unittest discover -s services/kerf-gen -t services/kerf-gen
```

CI also holds the unified workspace's dependencies to `deny.toml`, with
[cargo-deny](https://github.com/EmbarkStudios/cargo-deny): none with a known
vulnerability or a withdrawn release, each under a license the file names, all
from crates.io. To run it locally (with cargo-deny installed; it fetches the advisories
each time):

```bash
cargo deny --workspace check
```

Dependabot (`.github/dependabot.yml`) proposes newer crates for the workspace, and
newer actions for the workflows, in weekly pull requests that CI checks like any other.
Like `cargo update -p`, such a pull request can move crates in `Cargo.lock` that it
does not name, so read the lock file's diff, not only the list of updates.

The release gate also includes a manual window check: open a project, edit
it, restart it, enter Korean text, play/seek media, verify captions/mute, and
accept or reject an agent proposal.

## Licenses

Kerf is licensed under the **PolyForm Noncommercial License 1.0.0**
([LICENSE](LICENSE)) — source-available for noncommercial use only (personal,
hobby, educational, research, and noncommercial organizations). Commercial use
is not permitted without a separate commercial license from the copyright
holder.

```text
Required Notice: Copyright (c) 2026 LIM JUN SEONG (https://github.com/imjunseong958-droid/industrial-kerf)
```

The code Kerf carries from EffectCraft and FilmCraft remains MIT OR Apache-2.0,
and its text engine bundles fonts under the SIL OFL 1.1;
[licenses/README.md](licenses/README.md) lists where each part lives and holds
the license texts and notices.
