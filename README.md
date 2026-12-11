# Industrial Kerf

Industrial Kerf is a native, agent-first video editor. `kerf` opens the desktop
editor (a Rust app drawn with [GPUI](https://www.gpui.rs)) by default, on the
project last worked on when none is named; pass `--terminal` for the
project-scoped terminal agent. `kerf-mcp` is the project-scoped MCP server for
external agents (Claude, Cursor, Codex, and other MCP clients), which use their
own model setup without configuring a provider key in Kerf.

## Overview

- **One project owner (`kerfd`)**: `kerfd` starts on demand (one per project)
  and owns revisions, history, proposals, and render jobs. The desktop editor,
  terminal agent, and `kerf-mcp` all talk to it over local IPC so they never
  diverge. Idle shutdown defaults to 5 seconds after active clients leave, or
  10 minutes after one-shot commands (`KERFD_IDLE_TIMEOUT` in seconds, `0` to
  disable). `kerfd` logs warnings to `.kerf-runtime.log` in the project folder;
  `kerf` and `kerf-mcp` log to stderr (`RUST_LOG=debug` for verbose logs).
- **Text project format (`project.kerf`)**: A project is a plain-text document
  covering timeline cuts, effects, 3D/4D worlds, audio, and generation recipes.
  Agent changes are staged as reviewable proposals with diffs and atomic undo.
  Because projects are text, they merge and share cleanly through Git and
  GitHub (`kerf new`, `kerf sync`).
- **Streamlined studio UI**: The desktop editor is dark-only and focused on
  agent-driven editing—folders and conversations on the left, chat with Kerf in
  the center, and a neutral framed studio preview monitor with a scrub bar and
  transport controls on the right once there is a cut to show (no manual
  timeline, inspector, or media bin). Press **⌘J** / **Ctrl+J** to focus the
  composer; proposals appear as cards in the conversation with diffs, change
  reels, and stage previews to accept or reject in place.
- **Native rendering & audio**: Kerf renders in linear light on GPU, OpenCL
  compute cards (`KERF_GPU=opencl`), or CPU (`KERF_GPU=0`), and
  mixes audio in Rust across renders, live playback, and audio-reactive visuals.
  FFmpeg and ffprobe remain controlled native sidecars for decode, encode, and
  probing.
- **Bring your own models**: Kerf ships no AI models. Chat providers and
  external render/generation servers are configured separately (see
  [Model providers](#model-providers) and [Generation](#generation)).

## Build and run

```bash
cargo build --release -p kerfd --bin kerfd
cargo build --release -p kerf-editor --bin kerf-editor
cargo build --release -p kerf-cli --bin kerf
cargo build --release -p kerf-mcp --bin kerf-mcp
```

Building requires FFmpeg development libraries (`libavcodec`, `libavformat`,
`libavfilter`, `libswscale`, `libswresample`) discoverable via `pkg-config` or
`FFMPEG_DIR` (CI builds against FFmpeg 9), plus `libclang` (`libclang-dev` on
Debian/Ubuntu, LLVM with `LIBCLANG_PATH` on Windows, Command Line Tools on
macOS).

On Linux, GPUI and playback also need X11/Wayland, font, Vulkan, and ALSA
libraries:

```bash
sudo apt install libclang-dev libasound2-dev \
    libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libxcb1-dev \
    libx11-xcb-dev libfontconfig-dev libfreetype-dev libvulkan1 mesa-vulkan-drivers
```

On macOS, `kerf-editor` draws with Metal and builds with Command Line Tools
alone (Xcode is not required). On Windows, it draws with DirectX 11 and release
builds need `fxc.exe` from a Windows SDK; see
[apps/kerf-editor/README.md](apps/kerf-editor/README.md) for platform, launch,
and packaging details.

To build and install `kerf`, `kerfd`, `kerf-mcp`, and `kerf-editor` locally
(`~/.local/bin` and `~/Applications/Industrial Kerf.app` on macOS; override
with `KERF_LOCAL_BIN`, `KERF_LOCAL_LIB`, `KERF_LOCAL_APPS`):

```bash
scripts/install-kerf-local.sh        # or: cli, editor
```

### Opening the editor

Without a project, the editor reopens the most recent project—or opens the
launcher (new 16:9 / 9:16 / 1:1 project, open folder, or recent projects) when
there is none to return to. `--dir` or `KERF_PROJECT_DIR` opens a project
directly, and passing a local media file imports it first:

```bash
target/release/kerf
target/release/kerf --dir ./my-project
target/release/kerf --dir ./my-project clip.mp4
```

`kerf` locates `kerf-editor` beside itself, in the checkout's `target/`, or in
the installed macOS app (`KERF_EDITOR_BIN` overrides it), and locates `kerfd`
beside itself, in `target/`, or on `PATH` (`--kerfd` or `KERFD_BIN` overrides
it). `kerf://` links (`kerf://<project>/rev<N>@HH:MM:SS:FF`) open directly in
the running editor.

### CLI and terminal workflow

```bash
# Create and share a project
target/release/kerf new "My Film" --location ~/Movies --vertical --github
target/release/kerf sync --dir ~/Movies/"My Film"

# Run the terminal agent
target/release/kerf --terminal --dir ./my-project video.mp4
target/release/kerf --terminal --dir ./my-project -p "trim the first clip to two seconds"
target/release/kerf --terminal --dir ./my-project --skills
target/release/kerf --terminal --dir ./my-project --generate-docs
target/release/kerf --terminal --dir ./my-project --mcp
target/release/kerf --terminal --dir ./my-project --mcp-tools -p "use the connected research tool"
```

Project commands default to the current directory unless `--dir` or
`KERF_PROJECT_DIR` is set: `kerf load` (accept external edits to
`project.kerf`), `kerf proposals` / `kerf accept` / `kerf reject`,
`kerf preset` (portable `.kerfpreset` templates stored in `presets/`),
`kerf make` / `kerf takes` / `kerf shots`, `kerf export`
([Interchange](#interchange)), `kerf frame` / `kerf render` / `kerf bundle`,
and `kerf run <script.py>` (Python SDK).

For scripts and external tools:
- `kerf contract` prints the JSON version and capability contract (`kerf contract kernel --python` regenerates the Python SDK's kernel catalog).
- `--json` (on `kerf proposals`, `kerf accept`, `kerf reject`, and `kerf catalog`) and `--errors json` (on any command) emit machine-readable JSON.
- `kerf-bridge --dir <project>` (`cargo build -p kerf-bridge`) exposes the editor's line-delimited JSON command/event wire on stdio (`kerf-bridge --wire` prints the handshake; see `fixtures/protocol/bridge-v2`).

## Agents and MCP

Agents edit the same `project.kerf` document people do, with three code-first
tools (`solve`, `tx`, and `script` now live on the internal CLI/daemon layer and
are driven from Python via `kpy`):

| Tool | Purpose |
|---|---|
| `observe` | Read-only inspection (`op`: `state`, `frame`, `measure`, `catalog`). Reads compact project state, frames/contact sheets/G-buffer passes, media/sequence measurements (transcripts, scopes, loudness, cuts, flicker, world sheets), and catalogs/skills/manuals. Changes nothing. |
| `python` | Code-first authoring & mutation tool running Python with the bundled `kpy` SDK (`sdk/python/kpy`) inside an isolated lightweight OS sandbox (`RLIMIT_*`, isolated `TMPDIR`, scrubbed secrets). Covers timeline edits, programmable kernels (`.cube` LUTs, `title@1` rich text, 27 blend modes, track mattes), procedural `.glb` assets, 4D `World` scenes, Rust solvers (`kpy.solve`), Posterior v2 (`kpy.posterior`), and atomic `World.submit()` / `Project.stage()` proposals with automatic CAS proposal collection. |
| `produce` | Deliverables and external execution (`op`: `render`, `handoff`, `export_kpb`, `make`, `preview`, `job`, `scene`, `save_preset`). |

When media is imported, `kerfd` indexes scene cuts and loudness in the
background and builds a 960 px proxy in `.kerf/cache/derived` for fast draft
frames and previews. Editorial playbooks live in `skills/*/SKILL.md` (overridden
by `~/.kerf/skills` and `.kerf/skills`; list with `kerf --skills`, read via
`observe` `op: "catalog"` or `kerf://skill/<name>`).

The `kpy` Python SDK is bundled with Kerf so an installed build needs only Python 3
(plus NumPy and Pillow for image/mask helpers; `KERF_PYTHON_SDK` overrides the
path, `KERF_WORKER=0` disables the persistent `kerf worker` subprocess).

### Using `kerf-mcp`

`kerf-mcp` speaks JSON-RPC MCP over stdio and routes all mutations through
`kerfd` as proposals:

```bash
target/release/kerf-mcp --dir ./my-project --print-config   # print client JSON config
target/release/kerf-mcp --dir ./my-project                  # run stdio server
```

Keep `kerfd` beside `kerf-mcp`, on `PATH`, or set `KERFD_BIN`. Set
`KERF_MCP_NAMESPACE` to prefix tool names (for example `kerf.observe`).
Resources `kerf://document`, `kerf://reference`, `kerf://skill/<name>`, and
`kerf://manual/<topic>` mirror `observe`.

External stdio MCP servers can also be attached *into* Kerf's built-in chat and
terminal agent via `~/.kerf/mcp.json`, `<project>/.kerf/mcp.json`, or the
editor's **Settings → MCP** page (`--mcp-tools` or `KERF_ENABLE_MCP=1`;
`KERF_MCP_TIMEOUT_MS` sets the timeout, default 30 s).

Run `kerf --generate-docs` to write deterministic project/tool/skill docs under
`.kerf/docs/generated/` (never overwriting `.kerf/docs/conventions.md` or root
`AGENTS.md`; pass `--add-agents-pointer` to append an idempotent pointer).

### Local transcription (optional)

Speech transcription runs locally through `whisper.cpp` and never uploads media.
Configure a binary and GGML model before requesting transcripts:

```bash
export KERF_WHISPER_BIN=/absolute/path/to/whisper-cli
export KERF_WHISPER_MODEL=/absolute/path/to/ggml-base.bin
```

`KERF_WHISPER_CPP_VERSION` and `KERF_WHISPER_MODEL_VERSION` optionally pin
cache keys.

## Model providers

The editor is free. Kerf's hosted tier (**Settings → Account**,
`KERF_CLOUD_URL`) is not deployed yet. Until then, configure **Settings → Chat**
to use Claude Code, Codex, or your own API key. Provider keys are only needed
for Kerf's built-in chat and terminal agent, not for `kerf-mcp` or CLI usage.

| Provider | Key | Transports |
|---|---|---|
| Anthropic | `ANTHROPIC_API_KEY` | Messages SSE (default `claude-opus-5-5`) |
| OpenAI | `OPENAI_API_KEY` | Chat Completions or Responses |

Select providers and endpoints via CLI flags (`--provider`, `--model`,
`--api-mode responses`, `--reasoning-effort low|medium|high|...`, `--base-url`)
or `~/.kerf/config.json`. Never commit credentials into project folders.

```bash
export OPENAI_API_KEY=...
export OPENAI_BASE_URL=https://openrouter.ai/api/v1
target/release/kerf --terminal --provider openai --model anthropic/claude-sonnet-4 \
  --dir ./my-project -p "make a short vertical preview"
```

`KERF_AGENT_INPUT_BUDGET` adjusts the built-in agent's context compaction
budget (default `196608`).

## Generation

External generation and render models are configured in
`~/.kerf/generation.json` (`KERF_GENERATION` overrides the path) or via
**Settings → Generation**. API keys are stored in the OS keychain as
`generation/<provider>` (fallback `KERF_GENERATION_KEY`), never written into
the JSON file (`KERF_GENERATION_CACHE=off` disables provider model caching).

```json
{
  "providers": {
    "pod":    { "url": "https://example.trycloudflare.com" },
    "live":   { "url": "http://127.0.0.1:8190", "protocol": "posterior-v2" },
    "previs": { "run": ["vork", "render", "{ref}", "--out", "{out}"],
                "takes": { "reads": ["ref"] } }
  }
}
```

### Posterior v2 (real-time render models & `.kpb2` datasets)

Providers marked `"protocol": "posterior-v2"` (the **Render model** switch in
Settings → Generation) speak Kerf's model-agnostic
real-time rendering and training-packet protocol using the same API-key setup:

```bash
kerf posterior contract            # print the Posterior v2 JSON contract
kerf posterior check               # check server capabilities against this Kerf
kerf posterior probe               # end-to-end round-trip check on a small scene
kerf posterior inspect shot.kpb2   # validate a .kpb2 container (--verify checks observed pixels)
kerf posterior pack shot.kerf --frames 0..48 --scale 0.5 -o shot.kpb2
kerf posterior pack shot.kerf --holdout anchors=near2,seed=7,exposure=0.75 -o held.kpb2
kerf posterior pack shot.kerf --ref 12:hero -o shot.kpb2   # a paired reference: frame 12 of mesh clip `hero`
kerf posterior stream shot.kerf --frames 0..48,12..24 --chunk 4 -o made.kpb2
```

`kerf posterior pack` runs offline with no provider or network (`--holdout`
generates cross-time reprojection training targets). `--ref <frame>:<clip>`
(on `pack` and `stream`, repeatable) names a paired reference in every frame:
that frame as the `gen=mesh` clip shows in it, with where each of its pixels is
on the mesh at rest; a file holds it and says the gauge of those places, and a
session is sent it as slabs. Pass `--provider <name>`
when multiple Posterior v2 providers are configured.

An agent asks the same of `produce`: `export_kpb` with `kpb2` writes what `pack`
writes, with the same settings and checks, to a `.kpb2` path inside the project;
with `kpb2.live` it streams, as `stream` does, at most 33 frames, only in `auto`
and counted against its `previews`. A script sends one transaction with
`Project.submit()` and reads with `Project.observe()` (`kerf tx`, `kerf observe`).

A document says the same of a media it makes: a `render` step into a file named
`.kpb2` (in braces, or `{out}` where the media's own `path=` ends `.kpb2`) packs the sequence's frames as `pack` does, and `policy=` (with
`preserve=`, the least precision a model is held to what is observed from) says
what each packet asks of a render model. A later `generate` step can hand the
file on (`guide={packets.kpb2}`):

```
media take path="shots/take.mp4" rate=24 dur=48f video=1920x1080
  render s1 {packets.kpb2} policy=complete preserve=0.5 size=960x540
  generate model=renderer prompt="wet asphalt at dusk" guide={packets.kpb2}
```

The steps do not stream through a Posterior v2 provider themselves; that is
`kerf posterior stream` and `produce` `kpb2.live`.

What a render model answered is footage as it is, with nothing converted or
baked: a media whose file is such a `.kpb2` (`made.kpb2` above) plays its
`hdr_linear_rgb`, frame by frame, as the linear Rec.709 light it holds, light
above white and below black included, so a pixel the model was held to is in
the working picture bit for bit what it was sent. `confidence` is not
transparency: the picture is opaque. The file's own manifest says its frames,
size and rate, which an import or a `media replace` reads:

```
media m1 path="made.kpb2" rate=24 dur=48f video=960x540 bits=16 color=linear709
```

The file is checked against its SHA-256s when it is first read. A `.kpb2` of
packets no model has answered has no picture: its clip draws nothing, and the
media's problem says so.

### Reference server (`services/kerf-gen`)

`services/kerf-gen` is Kerf's Python reference server (Python 3.10+, serving
both `/v1` generation and `/v2` Posterior v2 with `kerf-reference` and
`kerf_gen.kpb2.Kpb2Dataset`):

```bash
services/kerf-gen/kerf-gen key add --data ~/kerf-gen --name laptop
services/kerf-gen/kerf-gen serve --data ~/kerf-gen --listen 127.0.0.1:8190 --model fake
```

`--model fake` needs no GPU (FFmpeg only). `--model wan-vace` runs Wan 2.1 VACE
1.3B on a GPU with PyTorch/diffusers/transformers and weights in
`KERF_GEN_WAN_VACE` (`/workspace/models/wan-vace-1.3b` by default). To access a
remote server, put a tunnel (such as `cloudflared tunnel --url http://127.0.0.1:8190`)
in front of it and enter its URL and key in **Settings → Generation**.

## Interchange

Export a sequence for another NLE with no Python or daemon required (agents can
do the same via `produce` with `op: "handoff"`):

```bash
kerf export cut.otio      # OpenTimelineIO: DaVinci Resolve, Premiere Pro
kerf export cut.fcpxml    # Final Cut Pro XML 1.9: Final Cut Pro, DaVinci Resolve
```

Use `--sequence <id>` to pick a sequence and `--format` when the extension is
non-standard. Every export lists omitted features (titles, generators, nested
sequences, captions, masks, effects, links, and audio mixes are not carried;
speed ramps export at average forward speed; transitions export as dissolves).

| | `.otio` | `.fcpxml` |
|---|---|---|
| Opens in | DaVinci Resolve; Premiere Pro | Final Cut Pro; DaVinci Resolve (17.4+) |
| Tracks | Preserved | First video track as primary storyline, rest as connected lanes |
| Track lock and mute | Neither | No lock; muted audio clips written disabled |
| Frame size & drop-frame TC | Stored as Kerf metadata | Carried |
| Transitions | Each as a dissolve | Cross dissolve on primary video track; cut elsewhere |
| Speed | Constant forward speed | Constant forward speed |
| Markers | Colors and notes | Notes only |
| Read back by Kerf | Yes | No |

`.otio` exports are verified against OpenTimelineIO 0.18.1 (when
`opentimelineio` is installed in `KERF_OTIO_PYTHON` or `python3`) and `.fcpxml`
exports against Apple's FCPXML 1.9 DTD (when `KERF_FCPXML_DTD` points to a
local copy with `xmllint` installed) in `crates/core/kerf-interchange/tests`.

## Verification

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --no-deps -- -D warnings
cargo test --workspace                                # fast local suite (skips #[ignore = "slow ..."] E2E tests)
cargo test --workspace -- --ignored --skip crash_on_purpose --skip real_keychain --skip real_footage_roto_under_a_shutter
```

Heavy FFmpeg render, multi-second daemon, and 3D solver E2E tests are marked `#[ignore = "slow ..."]` so local `cargo test` runs stay fast while CI runs both the fast and slow/E2E suites (plus Windows clippy and `cargo deny --workspace check` against `deny.toml`). Python SDK and `kerf-gen` tests run with:

```bash
KERF_BIN="$PWD/target/debug/kerf" KERFD_BIN="$PWD/target/debug/kerfd" \
  python3 -m unittest discover -s sdk/python/tests -t sdk/python
python3 -m unittest discover -s services/kerf-gen -t services/kerf-gen
```

The release gate also includes a manual window check: open a project, ask Kerf
for an edit, restart, enter Korean text, play/seek on the stage, verify
captions/mute, and accept or reject a proposal.

## Licenses

Kerf is licensed under the **PolyForm Noncommercial License 1.0.0**
([LICENSE](LICENSE)) — source-available for noncommercial use only (personal,
hobby, educational, research, and noncommercial organizations). Commercial use
requires a separate commercial license from the copyright holder.

```text
Required Notice: Copyright (c) 2026 LIM JUN SEONG (https://github.com/imjunseong958-droid/industrial-kerf)
```

Bundled fonts are under the SIL OFL 1.1; see
[licenses/README.md](licenses/README.md).
