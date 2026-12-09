//! A render model driven live from a playhead: the frames a playhead asks for, each drawn by the
//! engine as a Posterior v2 packet, streamed through a session of a [`PosteriorOracle`] a chunk
//! at a time, and what the model made handed back in order ([`drive`]).
//!
//! A frame's packet is the engine's own, as a `.kpb2` file holds the same frame: the caller
//! draws it (`kerf_render::kpb2::Packets::request`), clock included. Its continuity is the
//! engine's twice over. The packet's own clock says whether the frame follows on from the one
//! drawn before it or is a cut, the shot being the camera the picture is seen through, as in
//! training. The document's clock ([`kerf_oracle::stream_clock`]) says what the packet cannot
//! see: a drag's frame, the same frame asked for again, or a frame of another revision of the
//! document, and where it says the frame is a seek, a drag's or a redo after an edit, the frame
//! is sent as that. Then the session sends it as the model can take it
//! ([`kerf_generate_api::session::StreamState`]): a seek wherever the model does not hold what
//! it would follow on from.
//!
//! Bytes that repeat are sent once as a slab and named after, by the break-even rule of
//! [`SlabLedger`]; the ledger outlives the sessions of one drive, as the server's slabs do.
//!
//! A chunk the server did not take is handed back as dropped, and the session is opened again:
//! what the server holds of it is not known. Three such chunks in a row end the drive.

use kerf_generate_api::kpb2::FrameRequest;
use kerf_generate_api::posterior::{Continuity, SessionOpen, StreamC};
use kerf_generate_api::session::{Delivery, Outcome, Placement, SlabLedger, StreamState};
use kerf_model::{FrameAsk, Id, Project};
use kerf_oracle::{stream_clock, OracleContext, OracleError, PosteriorOracle, PosteriorSession};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashMap;

/// A frame a playhead asks for: the sequence's frame, the document's revision it is asked of
/// (any number that changes when the document does), and whether a drag asks for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    pub frame: i64,
    pub revision: u64,
    pub drag: bool,
}

impl Ask {
    /// Frame `frame` as a playhead that plays asks for it.
    pub fn play(frame: i64) -> Self {
        Self {
            frame,
            revision: 0,
            drag: false,
        }
    }
}

/// What [`drive`] asks of the model's side.
#[derive(Clone, Debug)]
pub struct LiveOptions {
    /// The model, or the first that does `forward`.
    pub model: Option<String>,
    /// The most frames one request carries, one the model takes; the most it takes up to 8
    /// where none is said.
    pub chunk: Option<u32>,
    /// Words that hold for the whole session.
    pub prompt: Option<String>,
    /// What a slab's round trip costs, as [`SlabLedger::new`] takes it.
    pub round_trip_bytes: u64,
}

impl Default for LiveOptions {
    fn default() -> Self {
        Self {
            model: None,
            chunk: None,
            prompt: None,
            round_trip_bytes: SlabLedger::ROUND_TRIP_BYTES,
        }
    }
}

/// A frame as [`drive`] hands it back: the sequence's frame, its number in its session, the
/// continuity the engine said and the one it was sent with, and what the model made of it.
#[derive(Clone, Debug, Serialize)]
pub struct LiveFrame {
    pub frame: i64,
    pub seq_id: u64,
    pub asked: Continuity,
    pub sent: Continuity,
    pub made: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_consistency_rms: Option<f64>,
    /// What the model said of the frame beside its tensors.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub model_says: Map<String, Value>,
}

/// Where the bytes of the frames went.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SlabCount {
    /// Slabs sent, bytes and all (`PUT`).
    pub sent: u64,
    /// Slabs the server held already when they would have been sent: nothing sent.
    pub held_already: u64,
    /// Tensors named by a slab held, their bytes not sent again.
    pub named: u64,
    /// Tensors whose bytes went in their frame.
    pub inline: u64,
    pub inline_bytes: u64,
    pub slab_bytes: u64,
}

/// What [`drive`] did.
#[derive(Clone, Debug, Serialize)]
pub struct LiveReport {
    pub model: String,
    pub chunk_frames: u32,
    pub size: [u32; 2],
    /// Sessions opened: one, and one more each time a chunk was not taken.
    pub sessions: u32,
    pub frames: Vec<LiveFrame>,
    pub slabs: SlabCount,
    /// Answers that came for a frame already handed back, and were dropped.
    pub late: u64,
    /// Frames the last session says it answered, as it closed.
    pub closed_frames: Option<u64>,
}

/// How many chunks in a row may go untaken before a drive gives up.
const MOST_UNTAKEN: u32 = 3;

/// Stream the frames `asks` names, of sequence `sequence` of `project`, through a session of
/// `oracle`'s at `size`: each drawn by `draw` as it is sent, a chunk at a time, and handed to
/// `made` in the order asked, each with the Stream C it was sent with, made or dropped.
/// Refused at once where the server cannot be reached, does not take the key, or serves no
/// model the options name; a chunk it does not take is handed back as dropped.
#[expect(
    clippy::too_many_arguments,
    reason = "the model, what to draw and where frames go are separate parts of one drive"
)]
pub fn drive(
    oracle: &dyn PosteriorOracle,
    project: &Project,
    sequence: &Id,
    size: [u32; 2],
    asks: &[Ask],
    draw: &mut dyn FnMut(i64) -> FrameRequest,
    options: &LiveOptions,
    ctx: &OracleContext,
    made: &mut dyn FnMut(&Delivery, &StreamC),
) -> Result<LiveReport, String> {
    let rate = project
        .sequence(sequence.as_str())
        .ok_or_else(|| format!("the project has no sequence `{sequence}`"))?
        .rate;
    let capabilities = oracle.capabilities(ctx).map_err(said)?;
    let model = match &options.model {
        Some(name) => capabilities
            .model(name)
            .ok_or_else(|| format!("the server serves no model `{name}`"))?,
        None => capabilities
            .models
            .iter()
            .find(|model| {
                model
                    .modes
                    .contains(&kerf_generate_api::posterior::Mode::Forward)
            })
            .ok_or("the server serves no model that does `forward`")?,
    };
    let takes = &model.supported_chunk_frames;
    let chunk = match options.chunk {
        Some(chunk) if takes.contains(&chunk) => chunk,
        Some(chunk) => {
            return Err(format!(
                "model `{}` takes {takes:?} frames at once, not {chunk}",
                model.name
            ));
        }
        None => takes
            .iter()
            .copied()
            .filter(|chunk| (1..=8).contains(chunk))
            .max()
            .or_else(|| takes.iter().copied().filter(|chunk| *chunk > 0).min())
            .ok_or_else(|| format!("model `{}` says no chunk of frames it takes", model.name))?,
    };
    let open = SessionOpen {
        model: model.name.clone(),
        size,
        chunk_frames: chunk,
        prompt: options.prompt.clone(),
        paired_refs: Vec::new(),
        extra: Map::new(),
    };
    let opened = || -> Result<(Box<dyn PosteriorSession + '_>, usize), String> {
        let session = oracle.open_session(&open, ctx).map_err(said)?;
        // Fewer frames at once than asked, where the server says so.
        let chunk = session.chunk_frames().clamp(1, chunk) as usize;
        Ok((session, chunk))
    };
    let (mut session, mut chunk_frames) = opened()?;
    let mut report = LiveReport {
        model: model.name.clone(),
        chunk_frames: chunk_frames as u32,
        size,
        sessions: 1,
        frames: Vec::with_capacity(asks.len()),
        slabs: SlabCount::default(),
        late: 0,
        closed_frames: None,
    };
    let mut ledger = SlabLedger::new(options.round_trip_bytes);
    let mut state = StreamState::new();
    let mut previous: Option<FrameAsk> = None;
    let mut untaken = 0;
    let mut late_before = 0;
    let mut at = 0;
    while at < asks.len() {
        if ctx.is_cancelled() {
            return Err("the stream was cancelled".to_owned());
        }
        let chunk = &asks[at..(at + chunk_frames).min(asks.len())];
        at += chunk.len();
        let mut frames = Vec::with_capacity(chunk.len());
        let mut stream_cs: HashMap<u64, StreamC> = HashMap::new();
        for ask in chunk {
            let mut request = draw(ask.frame);
            let now = FrameAsk {
                sequence: sequence.clone(),
                time: rate.time_of(ask.frame),
                revision: ask.revision,
                drag: ask.drag,
            };
            let clock = stream_clock(previous.as_ref(), &now, project);
            previous = Some(now);
            if matches!(
                clock.continuity,
                Continuity::Seek | Continuity::DragPreview | Continuity::EditDelta
            ) {
                request.stream_c.clock.continuity = clock.continuity;
            }
            place(oracle, ctx, &mut ledger, &mut request, &mut report.slabs)?;
            let sent = state.admit(&mut request, ask.frame);
            stream_cs.insert(sent.seq_id, request.stream_c.clone());
            frames.push(request);
        }
        let mut refused = None;
        let mut hand_on = |handed: Vec<Delivery>, frames: &mut Vec<LiveFrame>| {
            for delivery in handed {
                if let Some(stream_c) = stream_cs.get(&delivery.sent.seq_id) {
                    made(&delivery, stream_c);
                }
                frames.push(live_frame(&delivery));
            }
        };
        let taken = session.stream(
            &frames,
            ctx,
            &mut |response| match state.receive(response) {
                Ok(handed) => hand_on(handed, &mut report.frames),
                Err(why) => {
                    refused.get_or_insert(why);
                }
            },
        );
        if let Some(why) = refused {
            return Err(format!("the server answered out of turn: {why}"));
        }
        match taken {
            Ok(ended) => {
                untaken = 0;
                let why = ended.unwrap_or_else(|| "its answer ended without it".to_owned());
                hand_on(state.unanswered(&why), &mut report.frames);
            }
            Err(error) => {
                untaken += 1;
                let error = said(error);
                hand_on(
                    state.unanswered(&format!("its chunk was not taken: {error}")),
                    &mut report.frames,
                );
                if untaken >= MOST_UNTAKEN {
                    return Err(format!(
                        "{MOST_UNTAKEN} chunks in a row were not taken, the last: {error}"
                    ));
                }
                // What the server holds of the session is not known: open another.
                let _ = session.close(ctx);
                (session, chunk_frames) = opened()?;
                late_before += state.late();
                state = StreamState::new();
                report.sessions += 1;
            }
        }
    }
    report.late = late_before + state.late();
    report.closed_frames = session.close(ctx).ok().map(|closed| closed.frames);
    Ok(report)
}

/// Place each tensor of `request` ([`SlabLedger::place`]), sending each slab it says to send.
fn place(
    oracle: &dyn PosteriorOracle,
    ctx: &OracleContext,
    ledger: &mut SlabLedger,
    request: &mut FrameRequest,
    count: &mut SlabCount,
) -> Result<(), String> {
    let placed = ledger.place(request);
    for (placement, tensor) in placed.into_iter().zip(&request.tensors) {
        match placement {
            Placement::Inline => {
                count.inline += 1;
                count.inline_bytes += tensor.bytes().map_or(0, |bytes| bytes.len() as u64);
            }
            Placement::Held(_) => count.named += 1,
            Placement::Upload { sha256, bytes } => {
                let put = oracle.put_slab(&bytes, ctx).map_err(|error| {
                    ledger.forget(&sha256);
                    format!(
                        "`{}` could not be sent as a slab: {}",
                        tensor.name,
                        said(error)
                    )
                })?;
                if put.sha256 != sha256 {
                    return Err(format!(
                        "the server kept `{}` as slab {}, not {sha256}",
                        tensor.name, put.sha256
                    ));
                }
                match put.sent {
                    true => {
                        count.sent += 1;
                        count.slab_bytes += bytes.len() as u64;
                    }
                    false => count.held_already += 1,
                }
            }
        }
    }
    Ok(())
}

/// What went wrong, in the words of the side that said it.
fn said(error: OracleError) -> String {
    match error {
        OracleError::Unavailable(why)
        | OracleError::Backend(why)
        | OracleError::InvalidInput(why)
        | OracleError::ConvergenceFailed(why) => why,
        OracleError::Cancelled => "the stream was cancelled".to_owned(),
    }
}

fn live_frame(delivery: &Delivery) -> LiveFrame {
    let mut frame = LiveFrame {
        frame: delivery.sent.tag,
        seq_id: delivery.sent.seq_id,
        asked: delivery.sent.asked,
        sent: delivery.sent.continuity,
        made: false,
        dropped: None,
        elapsed_ms: None,
        observed_consistency_rms: None,
        model_says: Map::new(),
    };
    match &delivery.outcome {
        Outcome::Made(response) => {
            frame.made = true;
            frame.elapsed_ms = Some(response.manifest.elapsed_ms);
            frame.observed_consistency_rms = response.manifest.observed_consistency_rms;
            frame.model_says = response.manifest.extra.clone();
        }
        Outcome::Dropped(why) => frame.dropped = Some(why.clone()),
    }
    frame
}
