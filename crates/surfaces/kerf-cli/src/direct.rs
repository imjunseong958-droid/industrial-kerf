//! Direct project commands on the `kerf` CLI: `frame`, `render`, `bundle`, `check`,
//! `loudness`, `qc`, `inspect`, `edit`, `world`, `run`, `catalog`, and `cache clean`.
//!
//! Each command works on either a `.kerf` file directly or a project folder containing
//! `project.kerf` (defaulting to `--dir`, `KERF_PROJECT_DIR`, or the current directory) without
//! starting `kerfd`, making scripting and agent iteration single-binary and self-contained.
//! The one that reaches `kerfd` is `edit --propose`, which stages its script for review
//! instead of writing the file; `run` passes `--kerfd` on to the Python script it runs.

use anyhow::{anyhow, bail, Result};
use kerf_engine::media::derivatives::DerivativeCache;
use kerf_engine::render::still::{
    load_project_document, load_project_document_with_catalog, parse_pass,
    render_frame_png_with_catalog, write_multipass_bundle_with_catalog, FrameOptions,
    MultipassBundleSpec,
};
use kerf_engine::CancellationToken;
use kerf_model::{Catalog, Domain, FxDef, FxKind, ParamDef, ParamType};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, clap::Args)]
pub(crate) struct FrameArgs {
    /// `.kerf` document or project directory (defaults to `--dir` or `.`).
    pub(crate) project: Option<PathBuf>,
    /// Where in the sequence: seconds, frames with `f` (`48f`), or comma-separated list (`18f,70f,112f`) for a contact sheet.
    #[arg(long, default_value = "0f")]
    pub(crate) at: String,
    /// Sequence id to draw; the first sequence when omitted.
    #[arg(long)]
    pub(crate) sequence: Option<String>,
    /// Render pass: `picture`, `clay`, `depth`, `relative`, `normals`, `ids`, or `motion`.
    #[arg(long, default_value = "picture")]
    pub(crate) pass: String,
    /// Render only these clip ids as a white-on-black matte.
    #[arg(long)]
    pub(crate) matte: Vec<String>,
    /// Output scale as a fraction of the canvas (`1.0` is full size).
    #[arg(long, default_value_t = 1.0)]
    pub(crate) scale: f64,
    /// Burn captions into the picture.
    #[arg(long)]
    pub(crate) captions: bool,
    /// Draw this many frames on from `--at` and time them; the last is written.
    #[arg(long, default_value_t = 1)]
    pub(crate) frames: u32,
    /// Sample this many evenly spaced frames across the sequence and tile them into one PNG contact sheet.
    #[arg(long, value_name = "N")]
    pub(crate) sheet: Option<u32>,
    /// Enable GPU acceleration even when drawing a single frame.
    #[arg(long)]
    pub(crate) gpu: bool,
    /// Output PNG path.
    #[arg(long)]
    pub(crate) out: PathBuf,
}

#[derive(Debug, clap::Args)]
pub(crate) struct RenderArgs {
    /// `.kerf` document or project directory (defaults to `--dir` or `.`).
    pub(crate) project: Option<PathBuf>,
    /// Sequence id to render; the first sequence when omitted.
    #[arg(long)]
    pub(crate) sequence: Option<String>,
    /// 360p at 15 fps, encoded fast.
    #[arg(long)]
    pub(crate) draft: bool,
    /// `standard`, `review`, `prores_hq`, or `hevc_hdr`.
    #[arg(long, default_value = "standard")]
    pub(crate) preset: String,
    /// Render pass: `picture`, `clay`, `depth`, `relative`, `normals`, `ids`, or `motion`.
    #[arg(long, default_value = "picture")]
    pub(crate) pass: String,
    /// Render only these clip ids as a white-on-black matte.
    #[arg(long)]
    pub(crate) matte: Vec<String>,
    /// Omit audio from the rendered output.
    #[arg(long)]
    pub(crate) no_sound: bool,
    /// Bypass and do not populate disk frame and section caches (for true cold benchmarks).
    #[arg(long)]
    pub(crate) no_cache: bool,
    /// Output video file path.
    #[arg(long)]
    pub(crate) out: PathBuf,
}

#[derive(Debug, clap::Args)]
pub(crate) struct BundleArgs {
    /// `.kerf` document or project directory (defaults to `--dir` or `.`).
    pub(crate) project: Option<PathBuf>,
    /// Output lossless `.kpb` Kerf Pass Bundle path.
    #[arg(long)]
    pub(crate) out: PathBuf,
    /// Sequence id to render; the first sequence when omitted.
    #[arg(long)]
    pub(crate) sequence: Option<String>,
    /// Output dimensions `<W>x<H>` (defaults to sequence size).
    #[arg(long, value_name = "WxH")]
    pub(crate) size: Option<String>,
    /// Frame rate for multi-frame bundle sampling (defaults to sequence rate).
    #[arg(long, value_name = "N")]
    pub(crate) fps: Option<u32>,
    /// Number of frames to pack starting at `0f` (defaults to sequence duration at `--fps`).
    #[arg(long, value_name = "N")]
    pub(crate) frames: Option<usize>,
    /// Sequence timestamp for a 1-frame still bundle (e.g. `0f`, `1.5s`, or anchor).
    #[arg(long, value_name = "TIME")]
    pub(crate) at: Option<String>,
    /// Pack a 1-frame still bundle (at `--at`, or `0f` when omitted).
    #[arg(long)]
    pub(crate) still: bool,
    /// Comma-separated G-buffer passes to pack (default: `clay,depth,normals,ids,motion`).
    #[arg(long, value_name = "csv")]
    pub(crate) passes: Option<String>,
    /// Pack a clean `"bg"` pass when 2D/media or `bg_shell` layers exist alongside 3D clips (default: true; pass `--include-bg=false` to disable).
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = true,
        require_equals = true,
    )]
    pub(crate) include_bg: bool,
    /// Run zero-model PGL(3) clean-plate reconstruction + harmonic PDE fill on `"bg"` and pack foreground erasure `"mask"`.
    #[arg(long)]
    pub(crate) clean_plate: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct CatalogArgs {
    /// Exact catalog id (e.g. `color.lumetri`, `particles`, `neon-wipe`) or search keyword.
    pub(crate) query: Option<String>,
    /// Filter by kind: `effect`, `transition`, `generator`, `prop`, or `macro`.
    #[arg(long)]
    pub(crate) kind: Option<String>,
    /// Print structured JSON instead of a readable summary.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct InspectArgs {
    /// `.kerf` document or project directory (defaults to `--dir` or `.`).
    pub(crate) project: Option<PathBuf>,
    /// Sequence timestamp(s) to inspect: e.g. `18f`, `1.5s`, or comma-separated `18f,70f,112f`.
    #[arg(long, default_value = "0f")]
    pub(crate) at: String,
    /// Sequence id to inspect; the first sequence when omitted.
    #[arg(long)]
    pub(crate) sequence: Option<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct EditArgs {
    /// `.kerf` document or project directory (defaults to `--dir` or `.`).
    pub(crate) project: Option<PathBuf>,
    /// Edit script file (supports `let`, `for`, `grid`, `pills` macros), or `-` to read stdin.
    #[arg(long)]
    pub(crate) script: PathBuf,
    /// Validate and print diff without writing `project.kerf` or staging a proposal.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Include the macro-expanded canonical script in the JSON output.
    #[arg(long)]
    pub(crate) show_expanded: bool,
    /// Also print the document the script leaves, as the engine reads it (`view`, as
    /// `kerf check --view` gives it), and what the script set (`sets`): each clip it set
    /// something of with the names of what it set and of what it put back to unsaid
    /// (`cleared`), or `whole` for one it put there, and the keyed values it wrote as it
    /// wrote them (`written`).
    #[arg(long)]
    pub(crate) view: bool,
    /// With `--view`: tell each clip's pose keys (`poseKeys`) on the frames of this rate
    /// where a sequence has another, for a program that counts its own frames.
    #[arg(long, requires = "view")]
    pub(crate) view_fps: Option<f64>,
    /// Stage the edit script as a reviewable `kerfd` proposal instead of modifying `project.kerf` directly.
    #[arg(long)]
    pub(crate) propose: bool,
    /// Proposal author name when `--propose` is set (default: `"kerf-cli"`).
    #[arg(long)]
    pub(crate) author: Option<String>,
    /// Existing pending proposal id to revise as its next version when `--propose` is set.
    #[arg(long)]
    pub(crate) revise: Option<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct WorldArgs {
    #[command(subcommand)]
    pub(crate) action: WorldAction,
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum WorldAction {
    /// Bake a multi-frame projective UV atlas, harmonic K-handle cage, and SH light probe from a single (`WorldBakeSpec`) or multi-object batch (`WorldBakeBatchSpec`) JSON spec.
    Bake {
        /// Path to a `WorldBakeSpec` or `WorldBakeBatchSpec` JSON file (or `-` to read from stdin).
        spec: PathBuf,
        /// Optional output raw RGB atlas path (single-object specs only; overrides `out_atlas_rgb_path`).
        #[arg(long)]
        out_atlas: Option<PathBuf>,
    },
    /// Build a world from frames: the background as a shell, each masked layer as a body in front of it with its track, and every atlas baked. Reads a `WorldBuildSpec` and answers a `WorldBuildReport`, both JSON.
    Build {
        /// Path to a `WorldBuildSpec` JSON file; the paths in it are from its folder.
        spec: PathBuf,
    },
    /// Say what a video's frames show before a world is built from them: what moves in front of the background, and how far things are. Reads a `WorldObserveSpec` and answers a `WorldObserveReport`, both JSON.
    Observe {
        /// Path to a `WorldObserveSpec` JSON file; the paths in it are from its folder.
        spec: PathBuf,
    },
    /// Work out what a world object's `.glb` holds in numbers: its vertices in the file's frame, where its cage's joints rest, the matrices that bind its skin to them, and the keys its handles move by. Reads a `WorldCageSpec` and answers a `WorldCageReport`, both JSON.
    Cage {
        /// Path to a `WorldCageSpec` JSON file; the paths in it are from its folder.
        spec: PathBuf,
    },
    /// Fill the holes of a depth map from what is around them, in inverse depth: a tilted wall is carried across a hole as the wall it is.
    FillDepth {
        /// The depth map: `width*height` little-endian 32-bit floats, a row after a row.
        #[arg(long)]
        depth: PathBuf,
        /// Which pixels are known: `width*height` bytes, 0 for a hole.
        #[arg(long)]
        valid: PathBuf,
        /// The map's size in pixels, as `WIDTHxHEIGHT`.
        #[arg(long, value_name = "WxH")]
        size: String,
        /// Averaging sweeps of the correction at a hole's edge, which reaches about their square root in pixels.
        #[arg(long, value_name = "N", default_value_t = 40)]
        sweeps: usize,
        /// Where the filled map is written, as it was read.
        #[arg(long)]
        out: PathBuf,
    },
    /// Track moving-camera SE(3)/SO(3) poses (with automatic cut splitting and cross-shot Sim(3) relocalization) from a standalone video file.
    Track {
        /// Path to a local video file (e.g. `.mp4`, `.mov`).
        video: PathBuf,
        /// Disable automatic scene-cut splitting and track the video as a single shot.
        #[arg(long)]
        no_split_cuts: bool,
        /// Maximum number of frames to sample per solve.
        #[arg(long, value_name = "N")]
        max_frames: Option<usize>,
        /// Fixed vertical field of view in degrees (auto-estimated when omitted).
        #[arg(long, value_name = "DEG")]
        fov: Option<f64>,
        /// Times in seconds, with commas between, to say the camera at as well, or `@` and a file that holds them: the answer's `sampled` has a camera for each, on the shortest way between the two keys around it. Needs `--frame-size`.
        #[arg(
            long,
            value_name = "SECS,...|@FILE",
            allow_hyphen_values = true,
            requires = "frame_size"
        )]
        sample_at: Option<String>,
        /// The size in pixels of the frames the `--sample-at` cameras are for, as `WIDTHxHEIGHT`.
        #[arg(long, value_name = "WxH")]
        frame_size: Option<String>,
    },
    /// Read frames of a video for a world to be made from: up to `--max-frames` of them from its first to its last, each as raw RGB in a file, and as one line of JSON their numbers in the video, the times it shows them at, how long it plays, and the frames to look for motion layers on (`world segment`).
    Frames {
        /// Path to a local video file (e.g. `.mp4`, `.mov`).
        video: PathBuf,
        /// The most frames to read.
        #[arg(long, value_name = "N", default_value_t = 8)]
        max_frames: usize,
        /// Folder for the frames `f_0001.rgb`, `f_0002.rgb`, ...: `width*height*3` bytes each, a row after a row.
        #[arg(long, value_name = "DIR")]
        out_dir: PathBuf,
    },
    /// Print the compact `< 4 KB` Sovereign 4D World Matrix Sheet (`kerf.world.sheet.v1`), computed from a world's `project.kerf` and the `.glb` files its clips name.
    Sheet {
        /// World directory, or its `.kerf` document.
        world: PathBuf,
    },
    /// Split a video into motion layers: the background as a chain of homographies, each flat thing that moves another way, and the pixels neither accounts for. Writes one raw label map per sampled frame and prints the layers as one line of JSON.
    Segment {
        /// Path to a local video file (e.g. `.mp4`, `.mov`).
        video: PathBuf,
        /// Number of frames to sample, evenly from `--from` to `--to` (3 to 24).
        #[arg(long, value_name = "N", default_value_t = 12)]
        max_frames: usize,
        /// Most layers to find, the background among them (1 to 8).
        #[arg(long, value_name = "L", default_value_t = 3)]
        max_layers: usize,
        /// Width in pixels the frames are read at and the label maps are written at (64 to 1024, and never wider than the video).
        #[arg(long, value_name = "PX", default_value_t = 384)]
        work_width: u32,
        /// Where in the video to start, in seconds (its first frame when omitted).
        #[arg(long, value_name = "SECS")]
        from: Option<f64>,
        /// Where in the video to end, in seconds (its last frame when omitted).
        #[arg(long, value_name = "SECS")]
        to: Option<f64>,
        /// The rate, in frames a second, the answer's `frame_numbers` count the sampled frames at (the video's own when omitted).
        #[arg(long, value_name = "FPS")]
        frame_rate: Option<f64>,
        /// Folder for the label maps `labels_0000.u8`, `labels_0001.u8`, ...: `width*height` bytes each, 0 for the background, 1 and up for further layers, 255 for unassigned. Defaults to `<video name>_segment` under `--dir`, or under the current directory.
        #[arg(long, value_name = "DIR")]
        out_dir: Option<PathBuf>,
        /// Also write each label map as a grayscale PNG to look at.
        #[arg(long)]
        png: bool,
    },
}

#[derive(Debug, clap::Args)]
pub(crate) struct RunArgs {
    /// Python authoring script to execute with the `kerf` SDK on `PYTHONPATH`.
    pub(crate) script: PathBuf,
    /// Explicit Python interpreter override (defaults to `KERF_PYTHON`, workspace venv, then `python3`).
    #[arg(long)]
    pub(crate) python: Option<PathBuf>,
    /// Extra arguments forwarded verbatim to the Python script.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
}

pub(crate) fn resolve_document(
    project: Option<&Path>,
    requested_dir: Option<&Path>,
) -> Result<PathBuf> {
    let candidate = project
        .map(Path::to_path_buf)
        .or_else(|| requested_dir.map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let path = if candidate.is_dir() {
        candidate.join("project.kerf")
    } else {
        candidate
    };
    if !path.is_file() {
        bail!("no .kerf document at {}", path.display());
    }
    Ok(std::path::absolute(&path).unwrap_or(path))
}

fn project_folder(document: &Path) -> &Path {
    document
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(crate) fn run_frame(args: &FrameArgs, requested_dir: Option<&Path>) -> Result<()> {
    let path = resolve_document(args.project.as_deref(), requested_dir)?;
    let pass = parse_pass(&args.pass)?;
    let (project, catalog, _) = load_project_document_with_catalog(&path)?;
    let report = render_frame_png_with_catalog(
        &project,
        &catalog,
        &FrameOptions {
            sequence: args.sequence.clone(),
            at: args.at.clone(),
            scale: args.scale,
            captions: args.captions,
            frames: args.frames,
            sheet: args.sheet,
            pass,
            matte: args.matte.clone(),
            gpu: args.gpu,
            out: args.out.clone(),
        },
    )?;
    crate::say!("{}", serde_json::to_string(&report)?);
    Ok(())
}

pub(crate) fn run_render(args: &RenderArgs, requested_dir: Option<&Path>) -> Result<()> {
    let Some(preset) = kerf_engine::render::RenderPreset::parse(&args.preset) else {
        bail!(
            "unknown preset `{}`: use standard, review, prores_hq or hevc_hdr",
            args.preset
        );
    };
    let path = resolve_document(args.project.as_deref(), requested_dir)?;
    let pass = parse_pass(&args.pass)?;
    let (document, catalog, _) = load_project_document_with_catalog(&path)?;
    if let Some(parent) = args.out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let started = std::time::Instant::now();
    let sound = !args.no_sound && pass == kerf_model::Pass::Picture && args.matte.is_empty();
    kerf_engine::render::render_program::<fn(f64)>(
        &document,
        args.sequence.as_deref(),
        None,
        &kerf_engine::render::RenderOptions {
            output: args.out.to_string_lossy().into_owned(),
            draft: args.draft,
            preset,
            pass,
            matte: args.matte.clone(),
            sound,
            project_dir: Some(project_folder(&path).to_path_buf()),
            catalog: Some(catalog),
            frame_cache: if args.no_cache {
                kerf_engine::render::CacheFolder::Off
            } else {
                kerf_engine::render::CacheFolder::Default
            },
            section_cache: if args.no_cache {
                kerf_engine::render::CacheFolder::Off
            } else {
                kerf_engine::render::CacheFolder::Default
            },
            ..kerf_engine::render::RenderOptions::default()
        },
        None,
    )?;
    crate::say!(
        "{}",
        serde_json::to_string(&json!({
            "out": args.out,
            "pass": pass.name(),
            "seconds": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
        }))?
    );
    Ok(())
}

fn parse_size(raw: &str) -> Result<(u32, u32)> {
    let trimmed = raw.trim();
    let Some((w_s, h_s)) = trimmed.split_once('x').or_else(|| trimmed.split_once('X')) else {
        bail!("invalid --size `{raw}`: expected <W>x<H>, e.g. 640x360");
    };
    let w: u32 = w_s
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid width in --size `{raw}`"))?;
    let h: u32 = h_s
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid height in --size `{raw}`"))?;
    if w == 0 || h == 0 {
        bail!("--size dimensions must be positive, got `{raw}`");
    }
    Ok((w, h))
}

pub(crate) fn run_bundle(args: &BundleArgs, requested_dir: Option<&Path>) -> Result<()> {
    let path = resolve_document(args.project.as_deref(), requested_dir)?;
    let (project, catalog, _) = load_project_document_with_catalog(&path)?;
    let seq = match args.sequence.as_deref() {
        Some(id) => project
            .sequence(id)
            .ok_or_else(|| anyhow!("sequence `{id}` not found"))?,
        None => project
            .sequences
            .first()
            .ok_or_else(|| anyhow!("project has no sequences"))?,
    };
    let size = match args.size.as_deref() {
        Some(raw) => parse_size(raw)?,
        None => (seq.width, seq.height),
    };
    let fps = match args.fps {
        Some(0) => bail!("--fps must be >= 1"),
        Some(n) => n,
        None => (seq.rate.fps().round() as u32).max(1),
    };
    let frame_count = match args.frames {
        Some(0) => bail!("--frames must be >= 1"),
        Some(n) => n,
        None => ((seq.duration().seconds() * f64::from(fps)).round() as usize).max(1),
    };
    let still_at = match (args.at.as_deref(), args.still) {
        (Some(tok), _) => {
            let t = match kerf_lang::sequence_position(&project, seq, tok) {
                Ok(pos) => pos,
                Err(_) => {
                    let frame_idx = kerf_engine::render::still::parse_at_token(tok, seq.rate)?;
                    seq.rate.time_of(frame_idx)
                }
            };
            Some(t)
        }
        (None, true) => Some(kerf_model::Time::ZERO),
        (None, false) => None,
    };
    let raw_passes = args
        .passes
        .as_deref()
        .unwrap_or("clay,depth,normals,ids,motion");
    let mut pass_specs: Vec<(&'static str, kerf_model::Pass)> = Vec::new();
    for tok in raw_passes
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pass = parse_pass(tok)?;
        pass_specs.push((pass.name(), pass));
    }
    if pass_specs.is_empty() {
        bail!("--passes cannot be empty");
    }
    if let Some(parent) = args.out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let report = write_multipass_bundle_with_catalog(
        &project,
        &catalog,
        &MultipassBundleSpec {
            sequence: Some(seq.id.as_str()),
            passes: &pass_specs,
            size,
            fps,
            frame_count,
            still_at,
            include_clean_bg: args.include_bg,
            clean_plate: args.clean_plate,
        },
        &args.out,
    )?;
    let mut payload = json!({
        "out": args.out,
        "sequence": seq.id.as_str(),
        "width": report.width,
        "height": report.height,
        "frames": report.frames,
        "fps": report.fps,
        "passes": report.passes,
        "bytes": report.bytes,
        "elapsed_ms": report.elapsed_ms,
    });
    if let Some(gr) = report.clean_plate_ghost_reduction {
        payload["clean_plate_ghost_reduction"] = json!(gr);
    }
    if let Some(ip) = report.clean_plate_inpainted_fraction {
        payload["clean_plate_inpainted_fraction"] = json!(ip);
    }
    crate::say!("{}", serde_json::to_string(&payload)?);
    Ok(())
}

fn extract_suggested_scripts(diags: &[kerf_model::Diagnostic]) -> Vec<Value> {
    let mut fixes = Vec::new();
    for diag in diags {
        let entity = diag.entity.as_ref().map(kerf_model::Id::as_str);
        if diag.code == "pattern.occluded" || diag.code == "pattern.overlap" {
            if let (Some(clip), Some(rest)) = (entity, diag.message.split("try `fill_line=").nth(1))
                && let Some(val) = rest.split('`').next()
            {
                fixes.push(json!({
                    "code": diag.code,
                    "entity": clip,
                    "script": format!("set {clip} fill_line={val}"),
                }));
            }
        } else if diag.code == "transition.handles" {
            // Collect backticked `slip ...` suggestions directly from the validator message.
            let mut rest = diag.message.as_str();
            let mut scripts = Vec::new();
            while let Some(idx) = rest.find("`slip ") {
                let after = &rest[idx + 1..];
                if let Some(end) = after.find('`') {
                    scripts.push(after[..end].to_owned());
                    rest = &after[end + 1..];
                } else {
                    break;
                }
            }
            if !scripts.is_empty() {
                fixes.push(json!({
                    "code": diag.code,
                    "entity": entity,
                    "script": scripts.join("\n"),
                }));
            }
        } else if diag.code == "shape.pillarbox"
            && let (Some(clip), Some((_, rest))) = (entity, diag.message.split_once("set `"))
            && let Some(cmd) = rest.split('`').next()
        {
            let script = if cmd.starts_with(clip) {
                format!("set {cmd}")
            } else {
                format!("set {clip} {cmd}")
            };
            fixes.push(json!({
                "code": diag.code,
                "entity": clip,
                "script": script,
            }));
        }
    }
    fixes
}

/// The parameters that place a clip, in the order a clip that moves along one path
/// (`geodesic=true`) looks to them for how it eases from a key, and then those keyed on the
/// same frames with them.
fn pose_names(
    clip: &kerf_protocol::ViewClip,
) -> (&'static [&'static str], &'static [&'static str]) {
    if clip.kind == "generator" && clip.fx.as_deref() == Some("camera") {
        (&["pan", "tilt", "roll", "x", "y", "z"], &["fov"])
    } else {
        (&["rotate_x", "rotate_y", "rotation", "x", "y", "z"], &[])
    }
}

/// A clip's keyed pose numbers, each with a key on every frame where any of them has one, as
/// `{parameter: [[frame, value, easing], …]}`: for a program that keeps a pose per frame (a
/// world) and writes each back as it read it. A key a parameter did not have is where its
/// curve was at that frame, and the curve is cut there in two that draw it as before
/// ([`kerf_model::Param::keyed_at`]). A clip on one path eases every number alike, as the
/// first of `lead` with a key on the frame says, and that is the easing told for all of
/// them. None for a clip with no keyed pose number.
///
/// Frames are the sequence's, or with `fps` those of that rate: a key is then on the frame
/// nearest it (a half going to the later one), where two keys meet the first's value and
/// the last's easing stand, and a frame is `frame / fps` seconds. A number that is not
/// part of the one path (a camera's `fov`) keeps its own easing on it. A clip that is not
/// a camera with a key before its first frame or past its last has one on that frame too.
fn pose_keys(
    clip: &kerf_protocol::ViewClip,
    rate: kerf_model::Rate,
    fps: Option<f64>,
) -> Option<Value> {
    use kerf_model::{Interp, Keyframe, Param, Time};
    let (lead, others) = pose_names(clip);
    let frame_of = |key: &kerf_protocol::ViewKey| match fps {
        Some(fps) => (key.at * fps + 0.5).floor() as i64,
        None => key.frame,
    };
    let time_of = |frame: i64| match fps {
        Some(fps) => Time::from_seconds(frame as f64 / fps),
        None => Some(rate.time_of(frame)),
    };
    let keyed: Vec<(&str, &[kerf_protocol::ViewKey])> = lead
        .iter()
        .chain(others)
        .filter_map(|name| Some((*name, clip.props.get(*name)?.keys())))
        .filter(|(_, keys)| !keys.is_empty() && keys.iter().all(|key| key.value.is_number()))
        .collect();
    if keyed.is_empty() {
        return None;
    }
    let mut frames: std::collections::BTreeSet<i64> = keyed
        .iter()
        .flat_map(|(_, keys)| keys.iter().map(frame_of))
        .collect();
    // A world keeps an object's keys within its clip: one past either end is told on the
    // clip's first or last frame too, where its curve is then.
    if others.is_empty() {
        let last = match fps {
            Some(fps) => (clip.duration * fps).round() as i64 - 1,
            None => clip.duration_frames - 1,
        };
        if last >= 0 && frames.iter().any(|frame| *frame > last) {
            frames.insert(last);
        }
        if frames.iter().any(|frame| *frame < 0) {
            frames.insert(0);
        }
    }
    let one_path = matches!(
        clip.props.get("geodesic").and_then(|param| param.value()),
        Some(Value::Bool(true))
    );
    // Keys one to a frame, told on every frame of the clip's pose: the value the keys come
    // to there, and the easing from there once their curves are cut at the frames they had
    // no key on. The value is the uncut curve's, which a cut only draws to four places.
    let on_frames = |own: &std::collections::BTreeMap<i64, (f64, Interp)>| {
        let placed: Vec<Keyframe> = own
            .iter()
            .map(|(frame, (value, interp))| {
                Some(Keyframe {
                    at: time_of(*frame)?,
                    value: kerf_model::Value::Number(*value),
                    interp: *interp,
                })
            })
            .collect::<Option<_>>()?;
        let times: Vec<Time> = frames
            .iter()
            .map(|frame| time_of(*frame))
            .collect::<Option<_>>()?;
        let uncut = Param::Animated(placed);
        let Param::Animated(cut) = uncut.keyed_at(&times) else {
            return None;
        };
        times
            .iter()
            .map(|at| {
                let easing = cut.iter().find(|key| key.at == *at)?.interp;
                Some((uncut.value_at(*at).as_number()?, easing))
            })
            .collect::<Option<Vec<(f64, Interp)>>>()
    };
    let keys_by_frame = |keys: &[kerf_protocol::ViewKey]| {
        let mut own: std::collections::BTreeMap<i64, (f64, Interp)> = Default::default();
        for key in keys {
            // Where two keys meet on a frame the first's value and the last's easing stand.
            own.entry(frame_of(key))
                .and_modify(|(_, interp)| *interp = key.interp)
                .or_insert((key.value.as_f64().unwrap_or_default(), key.interp));
        }
        own
    };
    // A clip on one path eases all of `lead` alike from a key: as the first of them with a
    // key on that frame says. Those easings are a curve of their own, cut like any other
    // where only another parameter has a key.
    let leading = one_path
        .then(|| {
            let mut own: std::collections::BTreeMap<i64, (f64, Interp)> = Default::default();
            for name in lead.iter().rev() {
                if let Some((_, keys)) = keyed.iter().find(|(keyed, _)| keyed == name) {
                    for (frame, (_, interp)) in keys_by_frame(keys) {
                        own.insert(frame, (0.0, interp));
                    }
                }
            }
            (!own.is_empty()).then(|| on_frames(&own)).flatten()
        })
        .flatten();
    let mut said = serde_json::Map::new();
    for (name, keys) in &keyed {
        let told = on_frames(&keys_by_frame(keys))?;
        let listed: Vec<Value> = frames
            .iter()
            .zip(told.iter().enumerate())
            .map(|(frame, (index, (value, interp)))| {
                let interp = match &leading {
                    Some(leading) if lead.contains(name) => leading[index].1,
                    _ => *interp,
                };
                json!([frame, value, interp.name()])
            })
            .collect();
        said.insert((*name).to_owned(), Value::Array(listed));
    }
    Some(Value::Object(said))
}

/// `project` as the engine reads it, for a program that would otherwise read the text
/// itself: each sequence's timeline view (the one the editor draws from), the media as
/// written and the retired ids. A clip's keyed parameters are also there as `text` writes
/// them (`written`), for a program that writes the document back, and its pose numbers
/// keyed frame by frame (`poseKeys`, [`pose_keys`]): on the sequence's frames, or on those
/// of `pose_fps` in a sequence of another rate, which then says so (`poseFps`).
fn document_view(
    project: &kerf_model::Project,
    catalog: &kerf_model::Catalog,
    text: &str,
    pose_fps: Option<f64>,
) -> Value {
    let written = kerf_lang::keyed_as_written(text);
    let sequences: Vec<Value> = project
        .sequences
        .iter()
        .map(|sequence| {
            let view = kerf_runtime::timeline_view_for_with_catalog(
                project,
                catalog,
                Some(sequence.id.as_str()),
            );
            // A rate a program holds as a number is the sequence's where the document's own
            // words for that number come to it: `29.97` is 30000/1001.
            let pose_fps = pose_fps.filter(|fps| {
                // Up to the fastest rate a sequence may have, where two frames are two times.
                kerf_model::Rate::from_fps(*fps).is_ok()
                    && kerf_model::Rate::parse(&fps.to_string()).ok() != Some(sequence.rate)
            });
            let pose: std::collections::HashMap<&str, Value> = view
                .tracks
                .iter()
                .flat_map(|track| &track.clips)
                .filter_map(|clip| {
                    Some((clip.id.as_str(), pose_keys(clip, sequence.rate, pose_fps)?))
                })
                .collect();
            let mut tracks = json!(view.tracks);
            for clip in tracks
                .as_array_mut()
                .into_iter()
                .flatten()
                .filter_map(|track| track.get_mut("clips")?.as_array_mut())
                .flatten()
            {
                let id = clip["id"].as_str().unwrap_or_default().to_owned();
                if let Some(pose) = pose.get(id.as_str()) {
                    clip["poseKeys"] = pose.clone();
                }
                let as_written: serde_json::Map<String, Value> = written
                    .iter()
                    .filter(|w| w.sequence == sequence.id.as_str() && w.clip == id)
                    .map(|w| (w.param.clone(), json!(w.text)))
                    .collect();
                if !as_written.is_empty() {
                    clip["written"] = Value::Object(as_written);
                }
            }
            let mut said = json!({
                "id": sequence.id.as_str(),
                "rate": view.rate,
                "fps": view.fps,
                "dropFrame": view.drop_frame,
                "width": sequence.width,
                "height": sequence.height,
                "start": view.start,
                "duration": view.duration,
                "tracks": tracks,
            });
            if let Some(fps) = pose_fps {
                said["poseFps"] = json!(fps);
            }
            said
        })
        .collect();
    json!({
        "media": project
            .media
            .iter()
            .map(|media| json!({"id": media.id.as_str(), "path": media.path}))
            .collect::<Vec<_>>(),
        "retired": project.retired.iter().map(kerf_model::Id::as_str).collect::<Vec<_>>(),
        "sequences": sequences,
        // Each line's words as `[key, said]`, for what the view above leaves unsaid.
        "lines": kerf_lang::words_as_lexed(text),
    })
}

pub(crate) fn run_check(
    project: Option<&Path>,
    requested_dir: Option<&Path>,
    apply_fixes: bool,
    view: bool,
    view_fps: Option<f64>,
) -> Result<()> {
    // `-` is the document on stdin, for a program that holds one it has not written.
    let piped = project == Some(Path::new("-"));
    if piped && apply_fixes {
        bail!("--fix writes the document back, and one read from stdin has no file");
    }
    let path = if piped {
        // Where the document would be in its folder, in full as a document on disk is named.
        let named = requested_dir.unwrap_or(Path::new(".")).join("project.kerf");
        std::path::absolute(&named).unwrap_or(named)
    } else {
        resolve_document(project, requested_dir)?
    };
    let text = if piped {
        std::io::read_to_string(std::io::stdin())
            .map_err(|error| anyhow!("reading the document from stdin: {error}"))?
    } else {
        std::fs::read_to_string(&path)
            .map_err(|error| anyhow!("reading {}: {error}", path.display()))?
    };
    let folder = project_folder(&path);
    let catalog = kerf_model::look::load_project_catalog(folder).map_err(anyhow::Error::msg)?;
    kerf_engine::render::still::install_project_fonts(folder);

    let mut applied_scripts: Vec<String> = Vec::new();
    let mut failed_fixes: Vec<Value> = Vec::new();
    let mut current_text = text;

    if apply_fixes
        && let Ok((proj, errors, warnings)) =
            kerf_lang::parse_document_relaxed(&current_text, &catalog)
    {
        let mut all_diags = errors;
        all_diags.extend(warnings);
        let fixes = extract_suggested_scripts(&all_diags);
        if !fixes.is_empty() {
            let mut working = proj;
            let mut changed = false;
            for fix in &fixes {
                let Some(script) = fix.get("script").and_then(Value::as_str) else {
                    continue;
                };
                match kerf_lang::apply_script(&working, &catalog, script) {
                    Ok(applied) => {
                        working = applied.project;
                        applied_scripts.push(script.to_owned());
                        changed = true;
                    }
                    Err(diags) => {
                        failed_fixes.push(json!({
                            "script": script,
                            "errors": diags.iter().map(ToString::to_string).collect::<Vec<_>>(),
                        }));
                    }
                }
            }
            if changed {
                let updated = kerf_lang::print_document(
                    &working,
                    &catalog,
                    kerf_lang::PrintOptions::default(),
                );
                std::fs::write(&path, &updated)?;
                current_text = updated;
            }
        }
    }

    match kerf_lang::parse_document(&current_text, &catalog) {
        Ok(mut parsed) => {
            let fixes = extract_suggested_scripts(&parsed.warnings);
            // As the document writes it: before its paths are made the folder's.
            let read =
                view.then(|| document_view(&parsed.project, &catalog, &current_text, view_fps));
            parsed.project.resolve_paths(&catalog, folder);
            let missing_media: Vec<Value> = parsed
                .project
                .media
                .iter()
                .filter(|media| media.steps.is_empty() && !Path::new(&media.path).is_file())
                .map(|media| json!({ "id": media.id.as_str(), "path": media.path }))
                .collect();
            let sequences: Vec<Value> = parsed
                .project
                .sequences
                .iter()
                .map(|seq| {
                    let clips: usize = seq.tracks.iter().map(|t| t.clips.len()).sum();
                    json!({
                        "id": seq.id.as_str(),
                        "name": seq.name,
                        "size": format!("{}x{}", seq.width, seq.height),
                        "rate": seq.rate.fps(),
                        "duration_s": (seq.duration().seconds() * 1000.0).round() / 1000.0,
                        "tracks": seq.tracks.len(),
                        "clips": clips,
                        "markers": seq.markers.len(),
                    })
                })
                .collect();
            let mut warnings: Vec<String> =
                parsed.warnings.iter().map(ToString::to_string).collect();
            warnings.extend(kerf_engine::render::still::missing_glyph_warnings(
                &parsed.project,
            ));
            let mut out = json!({
                "ok": true,
                "path": path,
                "project": parsed.project.name,
                "media": parsed.project.media.len(),
                "missing_media": missing_media,
                "sequences": sequences,
                "warnings": warnings,
                "fixes": fixes,
                "applied_fixes": applied_scripts,
            });
            if !failed_fixes.is_empty() {
                out["failed_fixes"] = json!(failed_fixes);
            }
            if let Some(read) = read {
                out["view"] = read;
            }
            crate::say!("{}", serde_json::to_string(&out)?);
            Ok(())
        }
        Err(errors) => {
            let fixes = extract_suggested_scripts(&errors);
            let formatted: Vec<Value> = errors
                .iter()
                .map(|diag| {
                    json!({
                        "code": diag.code,
                        "entity": diag.entity.as_ref().map(kerf_model::Id::as_str),
                        "line": diag.span.map(|span| span.line),
                        "column": diag.span.map(|span| span.column),
                        "message": diag.message,
                    })
                })
                .collect();
            let mut out = json!({
                "ok": false,
                "path": path,
                "errors": formatted,
                "fixes": fixes,
                "applied_fixes": applied_scripts,
            });
            if !failed_fixes.is_empty() {
                out["failed_fixes"] = json!(failed_fixes);
            }
            // A document that is written as one and says what cannot be is still read, for
            // a program that would mend it: what it holds, beside why it is not taken.
            if view
                && let Ok((project, _)) =
                    kerf_lang::parse_document_as_far_as_read(&current_text, &catalog)
            {
                out["view"] = document_view(&project, &catalog, &current_text, view_fps);
            }
            crate::say!("{}", serde_json::to_string(&out)?);
            bail!("{} validation error(s) in {}", errors.len(), path.display());
        }
    }
}

pub(crate) fn run_loudness(
    project: Option<&Path>,
    sequence: Option<&str>,
    requested_dir: Option<&Path>,
) -> Result<()> {
    let path = resolve_document(project, requested_dir)?;
    let (document, _) = load_project_document(&path)?;
    let loudness = kerf_engine::analysis::loudness::measure_program(
        &document,
        sequence,
        project_folder(&path),
        &CancellationToken::new(),
    )?;
    crate::say!("{}", serde_json::to_string(&loudness.to_json())?);
    Ok(())
}

/// The folder of Kerf's cache that keeps what is derived of a file with no project.
const DERIVED_WITH_NO_PROJECT: &str = "derived";

/// `kerf picture <spec.json>`: what the engine makes of one picture, as one line of JSON.
pub(crate) fn run_picture(spec: &Path) -> Result<()> {
    let raw =
        std::fs::read_to_string(spec).map_err(|e| anyhow!("reading {}: {e}", spec.display()))?;
    let abs = std::path::absolute(spec).unwrap_or_else(|_| spec.to_path_buf());
    let base = abs
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let parsed: kerf_engine::analysis::picture::PictureSpec = serde_json::from_str(&raw)
        .map_err(|e| crate::coded("USAGE", format!("parsing PictureSpec JSON: {e}")))?;
    let report = kerf_engine::analysis::picture::run_picture_spec(&parsed, &base)
        .map_err(|e| anyhow!("{e}"))?;
    crate::say!("{}", serde_json::to_string(&report)?);
    Ok(())
}

/// `kerf scene <spec>`: a 3D scene's `.glb`, or a texture for one, as the spec's `op` asks.
pub(crate) fn run_scene(spec: &Path) -> Result<()> {
    let raw =
        std::fs::read_to_string(spec).map_err(|e| anyhow!("reading {}: {e}", spec.display()))?;
    let abs = std::path::absolute(spec).unwrap_or_else(|_| spec.to_path_buf());
    let base = abs
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let parsed: kerf_engine::analysis::scene_glb::SceneRequest = serde_json::from_str(&raw)
        .map_err(|e| crate::coded("USAGE", format!("parsing the scene spec's JSON: {e}")))?;
    let said = kerf_engine::analysis::scene_glb::run_scene_request(&parsed, &base)
        .map_err(|e| anyhow!("{e}"))?;
    crate::say!("{said}");
    Ok(())
}

/// No picture has more frames a second than this: a rate above it is a clock's.
const MOST_FRAMES_A_SECOND: f64 = 1000.0;

/// `kerf index <media>`: what the engine reads of a media file by itself, as one line of JSON.
/// What it makes is kept in the project's cache (`--dir`), or in Kerf's own with no project.
pub(crate) fn run_index(
    media: &Path,
    flash_luma: Option<f64>,
    requested_dir: Option<&Path>,
) -> Result<()> {
    if !media.is_file() {
        return Err(crate::coded(
            "MEDIA_NOT_FOUND",
            format!("{} is no file", media.display()),
        ));
    }
    if flash_luma.is_some_and(|luma| !(0.0..=255.0).contains(&luma)) {
        return Err(crate::coded("USAGE", "--flash-luma is from 0 to 255"));
    }
    // In the project's cache with a project, else in Kerf's own (`kerf cache clean` empties it).
    let cache = match requested_dir {
        Some(directory) if directory.is_dir() => DerivativeCache::new(directory),
        Some(directory) => {
            return Err(crate::coded(
                "USAGE",
                format!("--dir {} is no folder", directory.display()),
            ));
        }
        None => DerivativeCache::at(
            kerf_paths::cache_dir()
                .unwrap_or_else(|| std::env::temp_dir().join("kerf"))
                .join(DERIVED_WITH_NO_PROJECT),
        ),
    };
    let probe = kerf_engine::info(&media.to_string_lossy())?;
    let index = kerf_engine::media_index(media, &cache, &CancellationToken::new())?;
    let mut said = serde_json::to_value(&index)?;
    // Every list is there to read, an empty one included.
    for list in ["beats", "kicks", "snares"] {
        if said.get(list).is_none() {
            said[list] = serde_json::json!([]);
        }
    }
    said["media"] = serde_json::json!(kerf_paths::canonicalize(media)?);
    said["duration"] = serde_json::json!(probe.duration);
    // A picture that is a cover on a sound file has a clock's rate and no frames a second.
    let rate = probe
        .fps
        .filter(|rate| probe.width.is_some() && *rate > 0.0 && *rate <= MOST_FRAMES_A_SECOND);
    said["rate"] = serde_json::json!(rate);
    if let Some(luma) = flash_luma {
        said["flashes"] = match rate {
            Some(rate) => serde_json::json!(kerf_engine::bright_frames(media, rate, luma)?),
            None => serde_json::json!([]),
        };
    }
    crate::say!("{}", serde_json::to_string(&said)?);
    Ok(())
}

pub(crate) fn run_qc(
    project: Option<&Path>,
    sequence: Option<&str>,
    requested_dir: Option<&Path>,
) -> Result<()> {
    let path = resolve_document(project, requested_dir)?;
    let (document, _) = load_project_document(&path)?;
    let qc = kerf_engine::analysis::qc::picture_qc(
        &document,
        sequence,
        project_folder(&path),
        &CancellationToken::new(),
    )?;
    crate::say!("{}", serde_json::to_string(&qc)?);
    Ok(())
}

pub(crate) fn run_inspect(args: &InspectArgs, requested_dir: Option<&Path>) -> Result<()> {
    let path = resolve_document(args.project.as_deref(), requested_dir)?;
    let (document, catalog, _) = load_project_document_with_catalog(&path)?;
    let seq = match args.sequence.as_deref() {
        Some(id) => document
            .sequence(id)
            .ok_or_else(|| anyhow!("sequence `{id}` not found"))?,
        None => document
            .sequences
            .first()
            .ok_or_else(|| anyhow!("project has no sequences"))?,
    };
    let rate = seq.rate;
    let tokens: Vec<&str> = args
        .at
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() {
        bail!("--at cannot be empty");
    }
    let mut frames = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let time = match kerf_lang::sequence_position(&document, seq, tok) {
            Ok(pos) => pos,
            Err(_) => {
                let frame_idx = kerf_engine::render::still::parse_at_token(tok, rate)?;
                rate.time_of(frame_idx)
            }
        };
        let report = kerf_engine::analysis::shows::inspect_frame_with_catalog(
            &document,
            &catalog,
            Some(seq.id.as_str()),
            time,
        )?;
        frames.push(report);
    }
    if frames.len() == 1 {
        crate::say!("{}", serde_json::to_string_pretty(&frames[0])?);
    } else {
        crate::say!(
            "{}",
            serde_json::to_string_pretty(&json!({ "frames": frames }))?
        );
    }
    Ok(())
}

/// What a script's operations set of clips, in the order it did: for each `set`, the clip,
/// the names of what was set, which of those were put back to what they are unsaid
/// (`cleared`), and the keyed values as that line of `expanded` writes them; for each clip
/// put on the timeline under an id, that it is there `whole`.
fn script_sets(applied: &kerf_lang::Applied, expanded: &str) -> Vec<Value> {
    use kerf_model::{ClipChange, Op};
    let written = kerf_lang::keyed_as_a_script_writes(expanded);
    let mut sets = Vec::new();
    for (op, line) in applied.ops.iter().zip(&applied.lines) {
        match op {
            Op::Insert { targets, .. } | Op::Overwrite { targets, .. } => {
                sets.extend(
                    targets
                        .iter()
                        .filter_map(|(_, clip)| clip.id.as_ref())
                        .map(|id| json!({"clip": id.as_str(), "whole": true})),
                );
            }
            Op::Set { clip, changes } => {
                let (mut names, mut cleared) = (Vec::new(), Vec::new());
                for change in changes {
                    let (name, unsaid) = match change {
                        ClipChange::Param(name, value) => (name.as_str(), value.is_none()),
                        ClipChange::Enabled(_) => ("enabled", false),
                        ClipChange::Parent(parent) => ("parent", parent.is_none()),
                        _ => continue,
                    };
                    names.push(name);
                    if unsaid {
                        cleared.push(name);
                    }
                }
                let as_written: serde_json::Map<String, Value> = written
                    .iter()
                    .filter(|(at, of, param, _)| {
                        at == line && of == clip.as_str() && names.contains(&param.as_str())
                    })
                    .map(|(_, _, param, text)| (param.clone(), json!(text)))
                    .collect();
                sets.push(json!({
                    "clip": clip.as_str(),
                    "params": names,
                    "cleared": cleared,
                    "written": as_written,
                }));
            }
            _ => {}
        }
    }
    sets
}

pub(crate) fn run_edit(
    args: &EditArgs,
    requested_dir: Option<&Path>,
    kerfd: Option<&Path>,
) -> Result<()> {
    if !args.propose && (args.author.is_some() || args.revise.is_some()) {
        bail!("`--author` and `--revise` require `--propose`");
    }
    let path = resolve_document(args.project.as_deref(), requested_dir)?;
    let script_raw = if args.script.as_os_str() == "-" {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf
    } else {
        std::fs::read_to_string(&args.script)
            .map_err(|error| anyhow!("reading {}: {error}", args.script.display()))?
    };
    let folder = project_folder(&path);
    let catalog = kerf_model::look::load_project_catalog(folder).map_err(anyhow::Error::msg)?;

    let (runtime, base_revision, before_text) = if args.propose {
        let canonical_doc = folder.join("project.kerf");
        if path != canonical_doc {
            bail!(
                "`--propose` stages edits against the project's `project.kerf` ({}), not `{}`",
                canonical_doc.display(),
                path.display()
            );
        }
        let runtime = crate::runtime_for(folder, kerfd)?;
        let state = runtime.get_state().map_err(crate::runtime_error)?;
        crate::in_step(&state)?;
        let (revision, document) = runtime.get_document(false).map_err(crate::runtime_error)?;
        (Some(runtime), Some(revision), document)
    } else {
        let text = std::fs::read_to_string(&path)
            .map_err(|error| anyhow!("reading {}: {error}", path.display()))?;
        (None, None, text)
    };

    let parsed = kerf_lang::parse_document(&before_text, &catalog).map_err(|errs| {
        anyhow!(
            "parsing {}: {}",
            path.display(),
            errs.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        )
    })?;
    let expanded =
        kerf_lang::expand_script_for(Some(&parsed.project), &script_raw).map_err(|errs| {
            anyhow!(
                "macro expansion failed: {}",
                errs.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        })?;
    let facts = kerf_runtime::CachedFacts::new(folder);
    let applied =
        kerf_lang::apply_script_expanded_with(&parsed.project, &catalog, &facts, &expanded)
            .map_err(|errs| {
                anyhow!(
                    "edit script failed: {}",
                    errs.iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ")
                )
            })?;
    let after_text = kerf_lang::print_document(
        &applied.project,
        &catalog,
        kerf_lang::PrintOptions::default(),
    );
    let post_warnings: Vec<String> = kerf_model::validate(&applied.project, &catalog)
        .into_iter()
        .filter(|d| d.severity == kerf_model::Severity::Warning)
        .map(|d| d.to_string())
        .collect();
    let diff = kerf_lang::diff_text(&before_text, &after_text);
    let input_lines = script_raw
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
        .count();
    let expanded_lines = expanded.lines().filter(|l| !l.trim().is_empty()).count();

    let mut payload = if let (Some(runtime), Some(base_revision)) = (runtime, base_revision) {
        if args.dry_run {
            json!({
                "ok": true,
                "mode": "proposal_dry_run",
                "path": path,
                "dry_run": true,
                "baseRevision": base_revision,
                "ops": applied.ops.len(),
                "input_lines": input_lines,
                "expanded_lines": expanded_lines,
                "warnings": post_warnings,
                "diff": diff,
            })
        } else {
            let author =
                kerf_tools::client_author(Some(args.author.as_deref().unwrap_or("kerf-cli")));
            let staged = runtime
                .stage_script_proposal_by(
                    &crate::operation_key("cli-edit"),
                    base_revision,
                    &expanded,
                    Some(&script_raw),
                    &author,
                    args.revise.as_deref(),
                )
                .map_err(crate::runtime_error)?;
            let entry = staged
                .proposals
                .first()
                .ok_or_else(|| anyhow!("kerfd did not return the staged proposal"))?;
            json!({
                "ok": true,
                "mode": "proposal",
                "status": kerf_providers::status::AWAITING_REVIEW,
                "path": path,
                "dry_run": false,
                "proposalId": entry.proposal_id,
                "version": entry.version,
                "supersedes": entry.supersedes,
                "author": entry.author.name,
                "baseRevision": entry.base_revision,
                "ops": applied.ops.len(),
                "input_lines": input_lines,
                "expanded_lines": expanded_lines,
                "warnings": post_warnings,
                "diff": entry.document_diff,
            })
        }
    } else {
        if !args.dry_run {
            std::fs::write(&path, &after_text)?;
        }
        json!({
            "ok": true,
            "mode": "direct",
            "path": path,
            "dry_run": args.dry_run,
            "ops": applied.ops.len(),
            "input_lines": input_lines,
            "expanded_lines": expanded_lines,
            "warnings": post_warnings,
            "diff": diff,
        })
    };
    if args.show_expanded {
        payload["expanded"] = json!(expanded);
    }
    if args.view {
        payload["view"] = document_view(&applied.project, &catalog, &after_text, args.view_fps);
        payload["sets"] = json!(script_sets(&applied, &expanded));
    }
    crate::say!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

pub(crate) fn run_world(args: &WorldArgs, requested_dir: Option<&Path>) -> Result<()> {
    match &args.action {
        WorldAction::Bake { spec, out_atlas } => {
            let (raw, base_dir) = if spec.as_os_str() == "-" {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                let base = requested_dir
                    .map(Path::to_path_buf)
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                (buf, base)
            } else {
                let raw = std::fs::read_to_string(spec)
                    .map_err(|e| anyhow!("reading {}: {e}", spec.display()))?;
                let abs = std::path::absolute(spec).unwrap_or_else(|_| spec.clone());
                let base = abs
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                (raw, base)
            };
            let doc: Value = serde_json::from_str(&raw)
                .map_err(|e| anyhow!("parsing WorldBakeSpec JSON: {e}"))?;
            if doc
                .as_object()
                .and_then(|obj| obj.get("objects"))
                .is_some_and(Value::is_array)
            {
                if out_atlas.is_some() {
                    bail!(
                        "`--out-atlas` is only supported for single-object WorldBakeSpec; set `out_atlas_rgb_path` per object in a batch spec"
                    );
                }
                let batch: kerf_engine::analysis::world_atlas::WorldBakeBatchSpec =
                    serde_json::from_value(doc)
                        .map_err(|e| anyhow!("parsing WorldBakeBatchSpec JSON: {e}"))?;
                let report = kerf_engine::analysis::world_atlas::run_world_bake_batch_spec(
                    &batch, &base_dir,
                )
                .map_err(|e| anyhow!("{e}"))?;
                crate::say!("{}", serde_json::to_string(&report)?);
                return Ok(());
            }
            let mut parsed: kerf_engine::analysis::world_atlas::WorldBakeSpec =
                serde_json::from_value(doc)
                    .map_err(|e| anyhow!("parsing WorldBakeSpec JSON: {e}"))?;
            if let Some(out) = out_atlas {
                let candidate = if out.is_absolute() {
                    out.clone()
                } else if let Some(dir) = requested_dir {
                    dir.join(out)
                } else {
                    out.clone()
                };
                parsed.out_atlas_rgb_path =
                    Some(std::path::absolute(&candidate).unwrap_or(candidate));
            }
            let report =
                kerf_engine::analysis::world_atlas::run_world_bake_spec(&parsed, &base_dir)
                    .map_err(|e| anyhow!("{e}"))?;
            crate::say!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
        WorldAction::Build { spec } => {
            let raw = std::fs::read_to_string(spec)
                .map_err(|e| anyhow!("reading {}: {e}", spec.display()))?;
            let abs = std::path::absolute(spec).unwrap_or_else(|_| spec.clone());
            let base = abs
                .parent()
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
            let parsed: kerf_engine::analysis::world_build::WorldBuildSpec =
                serde_json::from_str(&raw).map_err(|e| {
                    crate::coded("USAGE", format!("parsing WorldBuildSpec JSON: {e}"))
                })?;
            let report = kerf_engine::analysis::world_build::run_world_build_spec(&parsed, &base)
                .map_err(|e| anyhow!("{e}"))?;
            crate::say!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
        WorldAction::Observe { spec } => {
            let raw = std::fs::read_to_string(spec)
                .map_err(|e| anyhow!("reading {}: {e}", spec.display()))?;
            let abs = std::path::absolute(spec).unwrap_or_else(|_| spec.clone());
            let base = abs
                .parent()
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
            let parsed: kerf_engine::analysis::world_observe::WorldObserveSpec =
                serde_json::from_str(&raw).map_err(|e| {
                    crate::coded("USAGE", format!("parsing WorldObserveSpec JSON: {e}"))
                })?;
            let report =
                kerf_engine::analysis::world_observe::run_world_observe_spec(&parsed, &base)
                    .map_err(|e| anyhow!("{e}"))?;
            crate::say!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
        WorldAction::Cage { spec } => {
            let raw = std::fs::read_to_string(spec)
                .map_err(|e| anyhow!("reading {}: {e}", spec.display()))?;
            let abs = std::path::absolute(spec).unwrap_or_else(|_| spec.clone());
            let base = abs
                .parent()
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
            let parsed: kerf_engine::analysis::world_cage::WorldCageSpec =
                serde_json::from_str(&raw).map_err(|e| {
                    crate::coded("USAGE", format!("parsing WorldCageSpec JSON: {e}"))
                })?;
            let report = kerf_engine::analysis::world_cage::run_world_cage_spec(&parsed, &base)
                .map_err(|e| anyhow!("{e}"))?;
            crate::say!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
        WorldAction::FillDepth {
            depth,
            valid,
            size,
            sweeps,
            out,
        } => {
            let (width, height) = size
                .split_once('x')
                .and_then(|(w, h)| Some((w.parse::<usize>().ok()?, h.parse::<usize>().ok()?)))
                .filter(|(w, h)| *w > 0 && *h > 0)
                .ok_or_else(|| crate::coded("USAGE", "--size is WIDTHxHEIGHT, in pixels"))?;
            let pixels = width
                .checked_mul(height)
                .filter(|pixels| pixels.checked_mul(4).is_some())
                .ok_or_else(|| crate::coded("USAGE", "--size is more pixels than a map has"))?;
            let read = |path: &Path, each: usize| -> Result<Vec<u8>> {
                let bytes =
                    std::fs::read(path).map_err(|e| anyhow!("reading {}: {e}", path.display()))?;
                if bytes.len() != pixels * each {
                    return Err(crate::coded(
                        "USAGE",
                        format!(
                            "{} holds {} bytes, and {width}x{height} is {}",
                            path.display(),
                            bytes.len(),
                            pixels * each
                        ),
                    ));
                }
                Ok(bytes)
            };
            let depth: Vec<f32> = read(depth, 4)?
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| f32::from_le_bytes(*bytes))
                .collect();
            let valid: Vec<bool> = read(valid, 1)?.iter().map(|known| *known != 0).collect();
            let filled = kerf_engine::analysis::world_depth::fill_depth(
                &depth, &valid, width, height, *sweeps,
            );
            let bytes: Vec<u8> = filled.iter().flat_map(|d| d.to_le_bytes()).collect();
            std::fs::write(out, bytes).map_err(|e| anyhow!("writing {}: {e}", out.display()))?;
            Ok(())
        }
        WorldAction::Track {
            video,
            no_split_cuts,
            max_frames,
            fov,
            sample_at,
            frame_size,
        } => {
            let aspect = match frame_size {
                Some(size) => {
                    let (w, h) = parse_size(size).map_err(|_| {
                        crate::coded("USAGE", "--frame-size is WIDTHxHEIGHT, in pixels")
                    })?;
                    Some(f64::from(w) / f64::from(h))
                }
                None => None,
            };
            let sample_at: Option<Vec<f64>> = match sample_at {
                None => None,
                Some(asked) => {
                    let listed = match asked.strip_prefix('@') {
                        Some(file) => std::fs::read_to_string(file)
                            .map_err(|e| anyhow!("reading {file}: {e}"))?,
                        None => asked.clone(),
                    };
                    let times: Option<Vec<f64>> = listed
                        .split(|c: char| c == ',' || c.is_whitespace())
                        .filter(|word| !word.is_empty())
                        .map(|word| word.parse::<f64>().ok().filter(|t| t.is_finite()))
                        .collect();
                    Some(times.ok_or_else(|| {
                        crate::coded(
                            "USAGE",
                            "--sample-at is times in seconds, with commas between",
                        )
                    })?)
                }
            };
            if let Some(deg) = fov
                && (!deg.is_finite() || !(1.0..=170.0).contains(deg))
            {
                bail!("--fov must be between 1 and 170 degrees, got {deg}");
            }
            let resolved = if video.is_absolute() {
                video.clone()
            } else if let Some(dir) = requested_dir {
                let under_dir = dir.join(video);
                if under_dir.is_file() || !video.is_file() {
                    under_dir
                } else {
                    video.clone()
                }
            } else {
                video.clone()
            };
            let result = kerf_engine::analysis::camera_track::track_video_file_cameras(
                &resolved,
                !*no_split_cuts,
                *max_frames,
                *fov,
            )
            .map_err(|e| anyhow!("{e}"))?;
            let mut said = serde_json::to_value(&result)?;
            if let (Some(times), Some(aspect)) = (&sample_at, aspect) {
                said["sampled"] = serde_json::to_value(
                    kerf_engine::analysis::world_frames::sample_track(&result, times, aspect),
                )?;
            }
            crate::say!("{}", serde_json::to_string(&said)?);
            Ok(())
        }
        WorldAction::Frames {
            video,
            max_frames,
            out_dir,
        } => {
            let base_dir = requested_dir
                .map(Path::to_path_buf)
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            // As `world track` reads its video: under `--dir`, unless it is only found from here.
            let video_path = match requested_dir {
                Some(dir)
                    if video.is_relative() && !dir.join(video).is_file() && video.is_file() =>
                {
                    std::path::absolute(video).unwrap_or_else(|_| video.clone())
                }
                _ => video.clone(),
            };
            let report = kerf_engine::analysis::world_frames::read_video_frames(
                &kerf_engine::analysis::world_frames::WorldFramesSpec {
                    video_path,
                    max_frames: *max_frames,
                    out_dir: out_dir.clone(),
                },
                &base_dir,
            )
            .map_err(|e| anyhow!("{e}"))?;
            crate::say!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
        WorldAction::Sheet { world } => {
            let resolved = if world.is_absolute() {
                world.clone()
            } else if let Some(dir) = requested_dir {
                dir.join(world)
            } else {
                world.clone()
            };
            let sheet = kerf_engine::analysis::world_sheet::sheet_at(&resolved)?;
            crate::say!("{}", serde_json::to_string(&sheet)?);
            Ok(())
        }
        WorldAction::Segment {
            video,
            max_frames,
            max_layers,
            work_width,
            from,
            to,
            frame_rate,
            out_dir,
            png,
        } => {
            let base_dir = requested_dir
                .map(Path::to_path_buf)
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            // As `world track` reads its video: under `--dir`, unless it is only found from here.
            let video_path = match requested_dir {
                Some(dir)
                    if video.is_relative() && !dir.join(video).is_file() && video.is_file() =>
                {
                    std::path::absolute(video).unwrap_or_else(|_| video.clone())
                }
                _ => video.clone(),
            };
            let spec = kerf_engine::analysis::world_segment::WorldSegmentSpec {
                video_path,
                max_frames: *max_frames,
                max_layers: *max_layers,
                work_width: *work_width,
                from: *from,
                to: *to,
                frame_rate: *frame_rate,
                out_dir: out_dir.clone(),
                png: *png,
            };
            let report =
                kerf_engine::analysis::world_segment::segment_video_layers(&spec, &base_dir)
                    .map_err(|e| anyhow!("{e}"))?;
            crate::say!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
    }
}

pub(crate) fn run_python(
    args: &RunArgs,
    requested_dir: Option<&Path>,
    kerfd: Option<&Path>,
) -> Result<()> {
    if !args.script.is_file() {
        bail!("python script not found: {}", args.script.display());
    }
    let mut cmd = kerf_tools::script::python_command(
        &args.script,
        &args.args,
        args.python.as_deref(),
        requested_dir,
        kerfd,
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "`kerf run` executes the user's Python authoring script directly in the foreground terminal with inherited stdio and Ctrl-C"
    )]
    let status = cmd
        .status()
        .map_err(|e| anyhow!("launching `{}`: {e}", cmd.get_program().to_string_lossy()))?;
    if !status.success() {
        bail!("script `{}` exited with {status}", args.script.display());
    }
    Ok(())
}

pub(crate) fn run_catalog(args: &CatalogArgs) -> Result<()> {
    let catalog = Catalog::builtin();
    let kind_filter = match args.kind.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None => None,
        Some("effect") => Some("effect"),
        Some("transition") => Some("transition"),
        Some("generator") => Some("generator"),
        Some("prop" | "property") => Some("prop"),
        Some("macro" | "macros") => Some("macro"),
        Some(other) => {
            bail!(
                "unknown --kind `{other}`: expected effect, transition, generator, prop, or macro"
            )
        }
    };
    let needle = args.query.as_deref().map(str::to_ascii_lowercase);

    if kind_filter == Some("macro") {
        let macros = [
            ("let", "let <var> = <expr>", "Pure immutable scalar/time binding (`let step = 24f`)."),
            ("for", "for <var> in <start>..<end> | [...] ... end", "Total bounded loop (<=256 iters) with `${expr}` interpolation and tuple destructuring."),
            ("grid", "grid rows=<R> cols=<C> at=<t> dur=<d> on=V1,... items=seq:s1,... [gap=0.02] [prefix=quad]", "Idempotent N-way split-screen layout with deterministic provenance IDs."),
            ("pills", "pills on=V2,V3 prefix=sub y=0.38 bg=#161624 color=#fff size=0.05 [prune=true] ... end", "Idempotent Lens-reconciled subtitle pill + title pairs (`0f..48f \"Text\"`)."),
        ];
        let matched: Vec<_> = macros
            .iter()
            .copied()
            .filter(|(n, s, d)| {
                needle.as_ref().is_none_or(|q| {
                    n.contains(q.as_str())
                        || s.to_ascii_lowercase().contains(q)
                        || d.to_ascii_lowercase().contains(q)
                })
            })
            .collect();
        if args.json {
            crate::say!(
                "{}",
                serde_json::to_string_pretty(
                    &matched
                        .iter()
                        .map(|(n, s, d)| json!({"name": n, "syntax": s, "doc": d}))
                        .collect::<Vec<_>>()
                )?
            );
        } else {
            for (n, s, d) in matched {
                crate::say!("{n:10} {s}\n           {d}");
            }
        }
        return Ok(());
    }

    if kind_filter == Some("prop") {
        let props: Vec<(&str, &ParamDef)> = catalog
            .props(Domain::Video)
            .iter()
            .map(|p| ("video", p))
            .chain(catalog.props(Domain::Audio).iter().map(|p| ("audio", p)))
            .filter(|(_, p)| {
                needle.as_ref().is_none_or(|q| {
                    p.name.to_ascii_lowercase().contains(q)
                        || p.doc.to_ascii_lowercase().contains(q)
                })
            })
            .collect();
        if args.json {
            let entries: Vec<Value> = props
                .iter()
                .map(|(domain, p)| param_json(p, Some(domain)))
                .collect();
            crate::say!("{}", serde_json::to_string_pretty(&entries)?);
        } else {
            for (domain, p) in props {
                crate::say!("{domain:5} {:18} {}", p.name, describe_param(p));
            }
        }
        return Ok(());
    }

    let exact_id = args
        .query
        .as_deref()
        .map(|q| q.split('@').next().unwrap_or(q));
    if let Some(id) = exact_id
        && let Some(def) = catalog.fx(id)
        && kind_filter.is_none_or(|k| k == def.kind.name())
    {
        if args.json {
            crate::say!("{}", serde_json::to_string_pretty(&fx_json(def, true))?);
        } else {
            print_fx_detail(def);
        }
        return Ok(());
    }

    let matches: Vec<&FxDef> = catalog
        .all()
        .filter(|fx| kind_filter.is_none_or(|k| k == fx.kind.name()))
        .filter(|fx| {
            needle.as_ref().is_none_or(|q| {
                fx.id.as_str().to_ascii_lowercase().contains(q)
                    || fx.category.to_ascii_lowercase().contains(q)
                    || fx.doc.to_ascii_lowercase().contains(q)
            })
        })
        .collect();

    if args.json {
        let detailed = matches.len() <= 8;
        let entries: Vec<Value> = matches.iter().map(|fx| fx_json(fx, detailed)).collect();
        crate::say!("{}", serde_json::to_string_pretty(&entries)?);
    } else if matches.len() == 1 {
        print_fx_detail(matches[0]);
    } else {
        for fx in &matches {
            crate::say!(
                "{:10} {:30} {:18} {}",
                fx.kind.name(),
                format!("{}@{}", fx.id, fx.version),
                fx.category,
                fx.doc
            );
        }
        if matches.is_empty() {
            crate::say!("no catalog entries matched");
        }
    }
    Ok(())
}

fn fx_json(def: &FxDef, include_params: bool) -> Value {
    let mut obj = json!({
        "id": def.id.as_str(),
        "ref": format!("{}@{}", def.id, def.version),
        "kind": def.kind.name(),
        "domain": def.domain.name(),
        "category": def.category,
        "doc": def.doc,
    });
    if include_params {
        obj["params"] = Value::Array(def.params.iter().map(|p| param_json(p, None)).collect());
    }
    obj
}

fn format_value(value: &kerf_model::Value) -> String {
    match value {
        kerf_model::Value::Number(v) => {
            if v.fract() == 0.0 && v.abs() < 1e12 {
                format!("{v:.0}")
            } else {
                format!("{v}")
            }
        }
        kerf_model::Value::Bool(v) => v.to_string(),
        kerf_model::Value::Text(v) | kerf_model::Value::Enum(v) => v.clone(),
        kerf_model::Value::Color(c) => c.to_string(),
    }
}

fn param_json(p: &ParamDef, domain: Option<&str>) -> Value {
    let mut obj = json!({
        "name": p.name,
        "type": p.ty.name(),
        "default": format_value(&p.default),
        "animatable": p.animatable,
        "doc": p.doc,
    });
    if let Some(domain) = domain {
        obj["domain"] = json!(domain);
    }
    if let Some(min) = p.min {
        obj["min"] = json!(min);
    }
    if let Some(max) = p.max {
        obj["max"] = json!(max);
    }
    if let Some(unit) = &p.unit {
        obj["unit"] = json!(unit);
    }
    if let ParamType::Enum(options) = &p.ty {
        obj["options"] = json!(options);
    }
    obj
}

fn describe_param(p: &ParamDef) -> String {
    let mut parts = vec![format!("{}={}", p.ty.name(), format_value(&p.default))];
    if let (Some(min), Some(max)) = (p.min, p.max) {
        parts.push(format!("{min}..{max}"));
    } else if let ParamType::Enum(options) = &p.ty {
        parts.push(options.join("|"));
    }
    if let Some(unit) = &p.unit {
        parts.push(format!("({unit})"));
    }
    if !p.doc.is_empty() {
        parts.push(format!("— {}", p.doc));
    }
    parts.join(" ")
}

fn print_fx_detail(def: &FxDef) {
    let kind_word = match def.kind {
        FxKind::Effect => "effect",
        FxKind::Transition => "transition",
        FxKind::Generator => "generator",
    };
    crate::say!("{}@{} ({kind_word}, {})", def.id, def.version, def.category);
    if !def.doc.is_empty() {
        crate::say!("  {}", def.doc);
    }
    for p in &def.params {
        crate::say!("  {:24} {}", p.name, describe_param(p));
    }
}

pub(crate) fn run_cache_clean() -> Result<()> {
    let Some(root) = kerf_paths::cache_dir() else {
        crate::say!(
            "{}",
            serde_json::to_string(&json!({
                "cache_dir": null,
                "removed_files": 0,
                "removed_bytes": 0,
            }))?
        );
        return Ok(());
    };
    let mut removed_files = 0u64;
    let mut removed_bytes = 0u64;
    for sub in ["frames", "sections", DERIVED_WITH_NO_PROJECT] {
        let dir = root.join(sub);
        if !dir.exists() {
            continue;
        }
        let mut stack = vec![dir.clone()];
        let mut dirs_post = Vec::new();
        while let Some(cur) = stack.pop() {
            dirs_post.push(cur.clone());
            if let Ok(rd) = std::fs::read_dir(&cur) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    if let Ok(meta) = entry.metadata() {
                        if meta.is_dir() {
                            stack.push(path);
                        } else if std::fs::remove_file(&path).is_ok() {
                            removed_files += 1;
                            removed_bytes += meta.len();
                        }
                    }
                }
            }
        }
        // Best-effort prune empty directories bottom-up so concurrent renderers writing new
        // cache entries never fail `kerf cache clean` with `Directory not empty`.
        for d in dirs_post.into_iter().rev() {
            let _ = std::fs::remove_dir(&d);
        }
    }
    crate::say!(
        "{}",
        serde_json::to_string(&json!({
            "cache_dir": root,
            "removed_files": removed_files,
            "removed_bytes": removed_bytes,
        }))?
    );
    Ok(())
}
