//! `kerf posterior`: Posterior v2, the protocol a render model is spoken to in, from a terminal:
//! the contract this Kerf speaks, what a provider of `generation.json` serves, a small scene run
//! through it end to end, and a `.kpb2` file read and checked.

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use kerf_generate::api::kpb2::{self, Container, Kind, Kpb2Manifest};
use kerf_generate::api::posterior::tensor_spec;
use kerf_generate::posterior::{client, probe, ProbeOptions};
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
    /// Read a `.kpb2` file: its frames, its tensors, each checked against its SHA-256, and,
    /// where it is training data, that no target frame is its own observation.
    Inspect {
        /// The `.kpb2` file.
        file: PathBuf,
    },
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
        PosteriorAction::Inspect { file } => {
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
                }))?
            );
        }
    }
    Ok(())
}
