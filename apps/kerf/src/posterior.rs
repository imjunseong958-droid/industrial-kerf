//! `kerf posterior`: Posterior v2, the protocol a render model is spoken to in, from a terminal:
//! the contract this Kerf speaks, what a provider of `generation.json` serves, a small scene run
//! through it end to end, a document's frames packed as a `.kpb2` file, and a `.kpb2` file read
//! and checked.

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use kerf_engine::compose::Accel;
use kerf_engine::render::kpb2::{pack, Anchors, HoldoutOptions, PackOptions, PacketOptions};
use kerf_generate::api::kpb2::{self, Container, Kind, Kpb2Manifest, TensorView};
use kerf_generate::api::posterior::{tensor_spec, Mode, PosteriorPolicy};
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
            let place = |path: &std::path::Path| {
                let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
                let folder = parent.unwrap_or(std::path::Path::new("."));
                kerf_paths::canonicalize(folder)
                    .ok()
                    .zip(path.file_name())
                    .map(|(folder, name)| folder.join(name))
            };
            let beside = document.parent().unwrap_or(std::path::Path::new("."));
            let named = std::iter::once(document.clone())
                .chain(project.media.iter().map(|media| beside.join(&media.path)));
            let target = place(out);
            if let Some(clash) = named
                .into_iter()
                .find(|path| target.is_some() && place(path) == target)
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
