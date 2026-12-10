//! `kerf posterior`: Posterior v2, the protocol a render model is spoken to in, from a terminal:
//! the contract this Kerf speaks, what a provider of `generation.json` serves, a small scene run
//! through it end to end, a document's frames packed as a `.kpb2` file, and a `.kpb2` file read
//! and checked.

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use kerf_engine::compose::Accel;
use kerf_engine::render::kpb2::{
    pack, Anchors, HoldoutOptions, PackOptions, PacketOptions, Packets,
};
use kerf_generate::api::kpb2::{self, Container, Kind, Kpb2Manifest, TensorView};
use kerf_generate::api::posterior::{tensor_spec, Mode, PosteriorPolicy};
use kerf_generate::api::session::Outcome;
use kerf_generate::live::{self, Ask, LiveOptions, Made, OracleContext};
use kerf_generate::posterior::{client, probe, ProbeOptions};
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Debug, Subcommand)]
pub enum PosteriorAction {
    /// Print Posterior v2 as this Kerf speaks it, as JSON: its version and header, the
    /// container's layout, the paths, the transports and every tensor of the catalog.
    Contract,
    /// Ask a Posterior v2 provider of `generation.json` what it serves, and say where it reads
    /// a tensor differently from this Kerf. Fails where it does.
    Check {
        /// The provider, by its name in `generation.json`; the only one there when absent.
        #[arg(long)]
        provider: Option<String>,
    },
    /// Run a small scene through a Posterior v2 provider as Kerf would: what it serves, a
    /// slab sent once, a session of frames with a cut, and the same frames as one `.kpb2`
    /// file. Every observed pixel is checked to come back unchanged. Prints what it found.
    Probe {
        /// The provider, by its name in `generation.json`; the only one there when absent.
        #[arg(long)]
        provider: Option<String>,
        /// The model; the first that does `forward` when absent.
        #[arg(long)]
        model: Option<String>,
        /// Width and height of the frames.
        #[arg(long, default_value = "16x8")]
        size: String,
        /// How many frames.
        #[arg(long, default_value_t = 6)]
        frames: u32,
        /// The frame that is a cut.
        #[arg(long, default_value_t = 3)]
        cut_at: u32,
    },
    /// Pack frames of a document as a `.kpb2` file, each tensor the number the engine computed:
    /// the picture as linear light, and the surface each pixel sees (depth, its place in the
    /// world and on its mesh at rest, normal, motion, which mesh), with each frame's camera,
    /// clock, lights and the meshes in view. Needs no key and no network.
    Pack {
        /// The `.kerf` document, or its project's folder.
        project: PathBuf,
        /// The sequence, by its id; the first when absent.
        #[arg(long = "seq")]
        sequence: Option<String>,
        /// The sequence's frames: `a..b` (from frame a up to, not with, b) or `a..=b`; all of
        /// them when absent.
        #[arg(long)]
        frames: Option<String>,
        /// The share of the sequence's size the frames are drawn at, from 1/16 to 1.
        #[arg(long, default_value_t = 1.0)]
        scale: f64,
        /// What every frame asks of the model: a mode (`forward`, `inverse`, `relight`,
        /// `harmonize`, `complete`, `compose_4d`), or a whole policy as JSON.
        #[arg(long)]
        policy: Option<String>,
        /// Hold each target frame out of its own observations, as training data:
        /// `anchors=near2` (every frame a target, observed from up to 2 frames on each side) or
        /// `anchors=0+8+16` (those frames shown as themselves, each other frame observed from
        /// the `nearest=2` of them nearest it), `seed=N`, `exposure=0.75` (the share of patches
        /// left observed) and `patch=16` (a patch's side in pixels), each optional,
        /// comma-separated. Each frame's Stream C says its role, `target` or `anchor`.
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        holdout: Option<String>,
        /// How many metres a frame height is: the catalog's lengths are metres, and a
        /// document's world is in frame heights.
        #[arg(long, default_value_t = 1.0)]
        metres_per_frame_height: f64,
        /// Measure the surfaces on the CPU, even where there is a GPU.
        #[arg(long)]
        cpu: bool,
        /// The `.kpb2` file to write.
        #[arg(short = 'o', long = "out")]
        out: PathBuf,
    },
    /// Stream frames of a document live through a Posterior v2 provider's render model, as a
    /// playhead asks for them: each drawn as `pack` packs it, sent in a session a chunk at a
    /// time, bytes that repeat sent once as a slab, a seek or cut sent as one. Writes the frames
    /// the model made as a `.kpb2` file, in the order asked, and prints each frame's fate.
    Stream {
        /// The `.kerf` document, or its project's folder.
        project: PathBuf,
        /// The sequence, by its id; the first when absent.
        #[arg(long = "seq")]
        sequence: Option<String>,
        /// The frames the playhead asks for, in order: `a..b` (from frame a up to, not with,
        /// b) or `a..=b`, several joined by commas, as `0..8,24..32` (a seek between them);
        /// all the sequence's when absent.
        #[arg(long)]
        frames: Option<String>,
        /// How many frames one request carries: one the model takes; the most it takes up to
        /// 8 when absent.
        #[arg(long)]
        chunk: Option<u32>,
        /// The provider, by its name in `generation.json`; the only one there when absent.
        #[arg(long)]
        provider: Option<String>,
        /// The model; the first that does `forward` when absent.
        #[arg(long)]
        model: Option<String>,
        /// The share of the sequence's size the frames are drawn at, from 1/16 to 1.
        #[arg(long, default_value_t = 1.0)]
        scale: f64,
        /// What every frame asks of the model: a mode, or a whole policy as JSON.
        #[arg(long)]
        policy: Option<String>,
        /// How many metres a frame height is.
        #[arg(long, default_value_t = 1.0)]
        metres_per_frame_height: f64,
        /// Measure the surfaces on the CPU, even where there is a GPU.
        #[arg(long)]
        cpu: bool,
        /// The `.kpb2` file the frames made are written to.
        #[arg(short = 'o', long = "out")]
        out: PathBuf,
    },
    /// Read a `.kpb2` file: its frames, its tensors, each checked against its SHA-256, and,
    /// where it is training data, that no target frame is its own observation.
    Inspect {
        /// The `.kpb2` file.
        file: PathBuf,
        /// Also check that every frame keeps what it observes: where its `precision` says a
        /// pixel is observed, its `footage_rgb` is, bit for bit, what was made of it
        /// (`hdr_linear_rgb`, or else `target_rgb` on frames not held out). Fails where not.
        #[arg(long)]
        verify: bool,
    },
}

/// `a..b` or `a..=b` as the frames from a up to, not with, the end.
fn frames(said: &str) -> Result<std::ops::Range<i64>> {
    let wrong =
        || anyhow::anyhow!("`--frames` is `a..b` or `a..=b`, as 0..24, and `{said}` is not");
    let (first, last) = said.split_once("..").ok_or_else(wrong)?;
    let (last, past) = match last.strip_prefix('=') {
        Some(last) => (last, 1),
        None => (last, 0),
    };
    let first: i64 = first.trim().parse().map_err(|_| wrong())?;
    let last: i64 = last.trim().parse().map_err(|_| wrong())?;
    Ok(first..last + past)
}

/// `a..b` ranges joined by commas, as the frames of `whole` a playhead asks for in turn.
fn asks(said: &str, whole: &std::ops::Range<i64>) -> Result<Vec<i64>> {
    let mut asked = Vec::new();
    for part in said
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let range = frames(part)?;
        if !range.is_empty() && (range.start < whole.start || range.end > whole.end) {
            bail!(
                "frames {part} are not all of the sequence: its frames are {}..{}",
                whole.start,
                whole.end
            );
        }
        asked.extend(range);
    }
    if asked.is_empty() {
        bail!("`--frames {said}` asks for no frame");
    }
    Ok(asked)
}

/// Where `path` is, however it is spelled: the part of it that exists resolved (links, `..`),
/// and the rest, which cannot be a link, put after it as written.
fn resolved(path: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::path::Component;
    if let Ok(found) = kerf_paths::canonicalize(path) {
        return Some(found);
    }
    let parts: Vec<Component<'_>> = path.components().collect();
    let (there, mut at) = (0..parts.len()).rev().find_map(|k| {
        let prefix: std::path::PathBuf = parts[..k].iter().collect();
        let prefix = match prefix.as_os_str().is_empty() {
            true => std::path::PathBuf::from("."),
            false => prefix,
        };
        kerf_paths::canonicalize(&prefix)
            .ok()
            .map(|found| (k, found))
    })?;
    for part in &parts[there..] {
        match part {
            Component::ParentDir => {
                at.pop();
            }
            Component::Normal(name) => at.push(name),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    Some(at)
}

/// Whether `a` and `b` are one file, where both are: the same device and inode.
#[cfg(unix)]
fn one_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn one_file(_: &std::path::Path, _: &std::path::Path) -> bool {
    false
}

/// Refused where `out` is the document or a file it names, however either is spelled: a `.kpb2`
/// file is written elsewhere.
fn refuse_clash(
    document: &std::path::Path,
    project: &kerf_model::Project,
    out: &std::path::Path,
) -> Result<()> {
    let beside = document.parent().unwrap_or(std::path::Path::new("."));
    let mut named = std::iter::once(document.to_path_buf())
        .chain(project.media.iter().map(|media| beside.join(&media.path)));
    let target =
        resolved(out).with_context(|| format!("cannot tell where {} is", out.display()))?;
    if let Some(clash) =
        named.find(|path| resolved(path).as_ref() == Some(&target) || one_file(out, path))
    {
        bail!(
            "{} is {}, which the document is or names: write the .kpb2 file elsewhere",
            out.display(),
            clash.display()
        );
    }
    if let Some(parent) = out.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot make {}", parent.display()))?;
    }
    Ok(())
}

/// A mode by its name, or a whole policy as JSON.
fn policy(said: &str) -> Result<PosteriorPolicy> {
    let policy = if said.trim_start().starts_with('{') {
        serde_json::from_str(said).context("`--policy` is not a policy")?
    } else {
        let mode: Mode = serde_json::from_value(Value::String(said.trim().to_owned()))
            .context("`--policy` is a mode or a policy as JSON")?;
        PosteriorPolicy {
            mode,
            ..PosteriorPolicy::default()
        }
    };
    if policy.mode == Mode::Unknown {
        bail!("`--policy {said}` asks for no mode this Kerf knows");
    }
    Ok(policy)
}

/// `anchors=…,seed=…,exposure=…,patch=…`, each optional.
fn holdout(said: &str) -> Result<HoldoutOptions> {
    let mut options = HoldoutOptions::default();
    let mut nearest_said = false;
    for part in said
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let (key, value) = part
            .split_once('=')
            .with_context(|| format!("`--holdout` takes `key=value`s, and `{part}` is not one"))?;
        let number = || format!("`--holdout {key}=` is a number, and `{value}` is not");
        match key {
            "anchors" => {
                options.anchors = match value.strip_prefix("near") {
                    Some(reach) => Anchors::Near(reach.parse().with_context(number)?),
                    None => Anchors::Frames(
                        value
                            .split('+')
                            .map(|frame| frame.trim().parse::<u32>())
                            .collect::<std::result::Result<_, _>>()
                            .with_context(|| {
                                format!("`anchors={value}` is `nearN`, or frames of the file joined by `+`")
                            })?,
                    ),
                };
            }
            "nearest" => {
                options.nearest = value.parse().with_context(number)?;
                nearest_said = true;
                if options.nearest == 0 {
                    bail!("`--holdout nearest=` is 1 or more: how many anchors observe a target");
                }
            }
            "seed" => options.seed = value.parse().with_context(number)?,
            "exposure" => options.keep_ratio = value.parse().with_context(number)?,
            "patch" => options.patch = value.parse().with_context(number)?,
            _ => bail!(
                "`--holdout` has no `{key}`: it takes anchors, nearest, seed, exposure and patch"
            ),
        }
    }
    if nearest_said && matches!(options.anchors, Anchors::Near(_)) {
        bail!(
            "`--holdout nearest=` is for anchors listed as frames (`anchors=0+8+16`): with \
             `anchors=nearN` every frame is observed from the N on each side of it"
        );
    }
    Ok(options)
}

/// Frame `k` of a tensor of a file of `frames` frames.
fn frame_of<'a>(view: &TensorView<'a>, frames: u32, k: u32) -> Result<&'a [u8]> {
    let bytes = view
        .data
        .with_context(|| format!("`{}` names a slab, not bytes", view.entry.name))?;
    let length = bytes.len() / frames.max(1) as usize;
    Ok(&bytes[k as usize * length..(k as usize + 1) * length])
}

/// Whether each frame keeps what it observes, by [`kpb2::verify_posterior_consistency`].
fn consistency(read: &Container<'_>, manifest: &Kpb2Manifest) -> Result<Value> {
    let (Some(footage), Some(precision)) = (read.tensor("footage_rgb"), read.tensor("precision"))
    else {
        return Ok(json!(
            "nothing observed: the file has no footage_rgb and precision"
        ));
    };
    let Some((against, made)) = ["hdr_linear_rgb", "target_rgb"]
        .into_iter()
        .find_map(|name| read.tensor(name).map(|view| (name, view)))
    else {
        return Ok(json!(
            "nothing made to check against: no hdr_linear_rgb or target_rgb"
        ));
    };
    // A held-out frame's target is what it truly looked like, not what it observes.
    let held_out: Vec<u32> = match (&manifest.cross_time_holdout, against) {
        (Some(holdout), "target_rgb") => {
            holdout.targets.iter().map(|target| target.frame).collect()
        }
        _ => Vec::new(),
    };
    let (mut checked, mut observed) = (0u32, 0u64);
    for k in (0..manifest.frames).filter(|k| !held_out.contains(k)) {
        let known: Vec<f32> = frame_of(&precision, manifest.frames, k)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| f32::from_le_bytes(*word))
            .collect();
        let least = manifest
            .stream_c
            .get(k as usize)
            .and_then(|c| c.policy.preserve_observed_min_precision)
            .unwrap_or(f64::MIN_POSITIVE);
        observed += kpb2::verify_posterior_consistency(
            frame_of(&footage, manifest.frames, k)?,
            &known,
            least,
            frame_of(&made, manifest.frames, k)?,
        )
        .map_err(|why| anyhow::anyhow!("frame {k} does not keep what it observes: {why}"))?;
        checked += 1;
    }
    Ok(json!({
        "against": against,
        "frames": checked,
        "held_out_frames_not_checked": held_out.len(),
        "observed_pixels_kept": observed,
    }))
}

/// `kerf posterior stream`: the frames `said_frames` of the document `project`, streamed
/// through the provider's model, those made written to `out`.
fn stream(
    project: &std::path::Path,
    packet_options: &PacketOptions,
    said_frames: Option<&str>,
    provider: Option<&str>,
    options: &LiveOptions,
    out: &std::path::Path,
) -> Result<()> {
    let document = crate::direct::resolve_document(Some(project), None)?;
    let (project, catalog, _) =
        kerf_engine::render::still::load_project_document_with_catalog(&document)?;
    refuse_clash(&document, &project, out)?;
    let name = out
        .file_name()
        .with_context(|| format!("{} names no file", out.display()))?;
    if let Ok(there) = std::fs::metadata(out) {
        let mut magic = [0u8; 4];
        let is_kpb2 = there.is_file()
            && std::fs::File::open(out)
                .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut magic))
                .is_ok()
            && magic == Kind::File.magic();
        if !(is_kpb2 || (there.is_file() && there.len() == 0)) {
            bail!(
                "{} is there and is not a .kpb2 file: the frames are written over a .kpb2 file alone",
                out.display()
            );
        }
    }
    let mut packets =
        Packets::new(&project, &catalog, packet_options).map_err(anyhow::Error::msg)?;
    let whole = packets.frames();
    let asked = match said_frames {
        Some(said) => asks(said, &whole)?,
        None => whole.clone().collect(),
    };
    let sequence = match packet_options.sequence.as_deref() {
        Some(id) => project.sequence(id),
        None => project.sequences.first(),
    }
    .map(|sequence| sequence.id.clone())
    .context("the project has no such sequence")?;
    let client = client(provider).map_err(anyhow::Error::msg)?;
    let size = packets.size();
    let asks: Vec<Ask> = asked.iter().copied().map(Ask::play).collect();
    let mut made = Vec::new();
    let report = live::drive(
        &client,
        &project,
        &sequence,
        size,
        &asks,
        &mut |frame| packets.request(frame),
        options,
        &OracleContext::default(),
        &mut |delivery, stream_c| {
            if let Outcome::Made(response) = &delivery.outcome {
                made.push(Made {
                    frame: delivery.sent.tag,
                    stream_c: stream_c.clone(),
                    response: response.clone(),
                });
            }
        },
    )
    .map_err(anyhow::Error::msg)?;
    let dropped: Vec<Value> = report
        .frames
        .iter()
        .filter_map(|frame| {
            let why = frame.dropped.as_ref()?;
            Some(json!({"frame": frame.frame, "why": why}))
        })
        .collect();
    let mut said = serde_json::to_value(&report)?;
    said["made"] = json!(made.len());
    said["dropped"] = json!(dropped.len());
    if made.is_empty() {
        crate::say!("{}", serde_json::to_string_pretty(&said)?);
        let why = dropped
            .first()
            .and_then(|first| first["why"].as_str())
            .unwrap_or("none was asked for");
        bail!("the model made no frame: {why}");
    }
    let mut extra = serde_json::Map::new();
    extra.insert(
        "kerf_stream".to_owned(),
        json!({
            "model": report.model,
            "frames": made.iter().map(|frame| frame.frame).collect::<Vec<_>>(),
            "dropped": dropped,
        }),
    );
    // Written beside `out` and named as it when whole: a failed write leaves what was there.
    let partial = out.with_file_name(format!(
        ".{}.{}.partial",
        name.to_string_lossy(),
        std::process::id()
    ));
    let written = std::fs::File::create(&partial)
        .map_err(|error| error.to_string())
        .and_then(|file| {
            let mut file = std::io::BufWriter::new(file);
            live::write_made(&mut file, size, &made, extra)?;
            std::io::Write::flush(&mut file).map_err(|error| error.to_string())
        })
        .and_then(|()| std::fs::rename(&partial, out).map_err(|error| error.to_string()));
    if let Err(why) = written {
        let _ = std::fs::remove_file(&partial);
        bail!("cannot write {}: {why}", out.display());
    }
    said["out"] = json!(out);
    crate::say!("{}", serde_json::to_string_pretty(&said)?);
    Ok(())
}

fn size(said: &str) -> Result<[u32; 2]> {
    let (width, height) = said
        .split_once('x')
        .context("`--size` is a width and a height, as 16x8")?;
    let [width, height] = [width, height].map(|side| side.trim().parse::<u32>().unwrap_or(0));
    if width == 0 || height == 0 {
        bail!("`--size` is a width and a height above 0, as 16x8");
    }
    Ok([width, height])
}

pub fn run(action: &PosteriorAction) -> Result<()> {
    match action {
        PosteriorAction::Contract => {
            crate::say!("{}", kerf_generate::posterior::contract());
        }
        PosteriorAction::Check { provider } => {
            let client = client(provider.as_deref()).map_err(anyhow::Error::msg)?;
            let capabilities = client.capabilities().map_err(anyhow::Error::msg)?;
            let disagreements = capabilities.disagreements();
            crate::say!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "provider": client.provider(),
                    "url": client.url(),
                    "capabilities": capabilities,
                    "disagreements": disagreements,
                }))?
            );
            if !disagreements.is_empty() {
                bail!(
                    "{} reads Posterior v2 differently from this Kerf: {}",
                    client.url(),
                    disagreements.join("; ")
                );
            }
        }
        PosteriorAction::Probe {
            provider,
            model,
            size: said,
            frames,
            cut_at,
        } => {
            let client = client(provider.as_deref()).map_err(anyhow::Error::msg)?;
            let report = probe(
                &client,
                &ProbeOptions {
                    model: model.clone(),
                    size: size(said)?,
                    frames: *frames,
                    cut_at: (*cut_at < *frames).then_some(*cut_at),
                    ..Default::default()
                },
            )
            .map_err(anyhow::Error::msg)?;
            crate::say!("{}", serde_json::to_string_pretty(&report)?);
        }
        PosteriorAction::Pack {
            project,
            sequence,
            frames: said_frames,
            scale,
            policy: said_policy,
            holdout: said_holdout,
            metres_per_frame_height,
            cpu,
            out,
        } => {
            let document = crate::direct::resolve_document(Some(project), None)?;
            let (project, catalog, _) =
                kerf_engine::render::still::load_project_document_with_catalog(&document)?;
            // A file the document is, or names, is never written over.
            refuse_clash(&document, &project, out)?;
            let options = PackOptions {
                packets: PacketOptions {
                    sequence: sequence.clone(),
                    scale: *scale,
                    policy: said_policy
                        .as_deref()
                        .map(policy)
                        .transpose()?
                        .unwrap_or_default(),
                    metres_per_frame_height: *metres_per_frame_height,
                    accel: if *cpu { Accel::Never } else { Accel::Settled },
                },
                frames: said_frames.as_deref().map(frames).transpose()?,
                holdout: said_holdout.as_deref().map(holdout).transpose()?,
            };
            let report = pack(&project, &catalog, &options, out).map_err(anyhow::Error::msg)?;
            let mut said = serde_json::to_value(&report)?;
            said["out"] = json!(out);
            crate::say!("{}", serde_json::to_string_pretty(&said)?);
        }
        PosteriorAction::Stream {
            project,
            sequence,
            frames: said_frames,
            chunk,
            provider,
            model,
            scale,
            policy: said_policy,
            metres_per_frame_height,
            cpu,
            out,
        } => stream(
            project,
            &PacketOptions {
                sequence: sequence.clone(),
                scale: *scale,
                policy: said_policy
                    .as_deref()
                    .map(policy)
                    .transpose()?
                    .unwrap_or_default(),
                metres_per_frame_height: *metres_per_frame_height,
                accel: if *cpu { Accel::Never } else { Accel::Settled },
            },
            said_frames.as_deref(),
            provider.as_deref(),
            &LiveOptions {
                model: model.clone(),
                chunk: *chunk,
                ..LiveOptions::default()
            },
            out,
        )?,
        PosteriorAction::Inspect { file, verify } => {
            let bytes =
                std::fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
            let read = Container::parse(&bytes, Kind::File)
                .with_context(|| format!("{} is not a .kpb2 file", file.display()))?;
            read.verify_hashes()
                .with_context(|| format!("{} is not as it was written", file.display()))?;
            let manifest: Kpb2Manifest = read.manifest_as()?;
            let holdout = match &manifest.cross_time_holdout {
                Some(_) => Some(
                    kpb2::verify_cross_time_holdout(&read)
                        .map_err(anyhow::Error::msg)
                        .with_context(|| {
                            format!("{} does not hold to its holdout", file.display())
                        })?,
                ),
                None => None,
            };
            let consistency = match verify {
                true => Some(consistency(&read, &manifest).with_context(|| {
                    format!("{} does not keep what it observes", file.display())
                })?),
                false => None,
            };
            let tensors: Vec<serde_json::Value> = read
                .entries
                .iter()
                .map(|entry| {
                    serde_json::json!({
                        "name": entry.name,
                        "dtype": entry.dtype,
                        "shape": entry.shape,
                        "stream": tensor_spec(&entry.name).map(|spec| spec.stream),
                    })
                })
                .collect();
            crate::say!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "frames": manifest.frames,
                    "size": manifest.size,
                    "bytes": bytes.len(),
                    "tensors": tensors,
                    "hashes": "verified",
                    "cross_time_holdout": holdout,
                    "posterior_consistency": consistency,
                }))?
            );
        }
    }
    Ok(())
}
