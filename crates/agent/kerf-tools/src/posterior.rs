//! A document's frames streamed live through a Posterior v2 provider's render model, as a
//! playhead asks for them, and the frames the model made written as one `.kpb2` file: what
//! `kerf posterior stream` does for the person, and `produce` `posterior_stream` for an agent.
//!
//! Each frame is drawn as `kerf posterior pack` packs it ([`Packets::request`]) and sent in one
//! session a chunk at a time ([`live::drive`]). The provider is spoken to with the person's key,
//! which goes in a request's header alone: it is in no answer, error or file of this module.

use kerf_engine::render::kpb2::{PacketOptions, Packets};
use kerf_generate::api::kpb2::Kind;
use kerf_generate::api::session::Outcome;
use kerf_generate::live::{self, Ask, LiveOptions, Made, OracleContext};
use kerf_generate::posterior::PosteriorClient;
use kerf_model::{Catalog, Project};
use serde_json::{json, Value};
use std::path::Path;

/// A stream that wrote nothing: why, and what it said of each frame where it got that far.
#[derive(Debug)]
pub struct NotStreamed {
    pub why: String,
    pub said: Option<Value>,
}

impl From<String> for NotStreamed {
    fn from(why: String) -> Self {
        Self { why, said: None }
    }
}

/// `a..b` (from frame a up to, not with, b) or `a..=b`, several joined by commas, as the frames
/// of `whole` a playhead asks for in turn: `0..8,24..32` plays 8 frames, seeks and plays 8 more.
pub fn asks(said: &str, whole: &std::ops::Range<i64>) -> Result<Vec<i64>, String> {
    let mut asked = Vec::new();
    for part in said
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let range = kerf_engine::render::kpb2::parse_frames(part)?;
        if !range.is_empty() && (range.start < whole.start || range.end > whole.end) {
            return Err(format!(
                "frames {part} are not all of the sequence: its frames are {}..{}",
                whole.start, whole.end
            ));
        }
        asked.extend(range);
    }
    if asked.is_empty() {
        return Err(format!("`{said}` asks for no frame"));
    }
    Ok(asked)
}

/// The frames `asked` of `project` (each frame of its sequence when none), drawn as
/// `packet_options` says and streamed through `client`'s model as `options` says; those it made
/// written to `out` as a `.kpb2` file, in the order asked. Answers what happened to each frame,
/// the session's slabs and `out`, as JSON.
///
/// Refused, writing nothing, where `out` is something other than a `.kpb2` file or an empty
/// file, where the model made no frame, or where the provider could not be spoken to. `out` is
/// written beside itself under another name and takes its name when whole: a stream that fails
/// leaves what was there.
pub fn stream(
    project: &Project,
    catalog: &Catalog,
    packet_options: &PacketOptions,
    asked: Option<&str>,
    client: &PosteriorClient,
    options: &LiveOptions,
    out: &Path,
) -> Result<Value, NotStreamed> {
    let name = out
        .file_name()
        .ok_or_else(|| format!("{} names no file", out.display()))?;
    if let Ok(there) = std::fs::metadata(out) {
        let mut magic = [0u8; 4];
        let is_kpb2 = there.is_file()
            && std::fs::File::open(out)
                .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut magic))
                .is_ok()
            && magic == Kind::File.magic();
        if !(is_kpb2 || (there.is_file() && there.len() == 0)) {
            return Err(format!(
                "{} is there and is not a .kpb2 file: the frames are written over a .kpb2 file alone",
                out.display()
            )
            .into());
        }
    }
    let mut packets = Packets::new(project, catalog, packet_options)?;
    let whole = packets.frames();
    let asked = match asked {
        Some(said) => asks(said, &whole)?,
        None => whole.clone().collect(),
    };
    let sequence = match packet_options.sequence.as_deref() {
        Some(id) => project.sequence(id),
        None => project.sequences.first(),
    }
    .map(|sequence| sequence.id.clone())
    .ok_or("the project has no such sequence".to_owned())?;
    let size = packets.size();
    let asks: Vec<Ask> = asked.iter().copied().map(Ask::play).collect();
    let mut made = Vec::new();
    let report = live::drive(
        client,
        project,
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
    )?;
    let dropped: Vec<Value> = report
        .frames
        .iter()
        .filter_map(|frame| {
            let why = frame.dropped.as_ref()?;
            Some(json!({"frame": frame.frame, "why": why}))
        })
        .collect();
    let mut said = serde_json::to_value(&report).map_err(|error| error.to_string())?;
    said["made"] = json!(made.len());
    said["dropped"] = json!(dropped.len());
    if made.is_empty() {
        let why = dropped
            .first()
            .and_then(|first| first["why"].as_str())
            .unwrap_or("none was asked for");
        return Err(NotStreamed {
            why: format!("the model made no frame: {why}"),
            said: Some(said),
        });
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
        return Err(format!("cannot write {}: {why}", out.display()).into());
    }
    said["out"] = json!(out);
    Ok(said)
}
