//! Generative rendering / neural guide synthesis oracle contract bridged to `kerf-generate-api`,
//! and the render model that makes frames as the engine draws them ([`PosteriorOracle`]).

use crate::{OracleBackendKind, OracleContext, OracleDescriptor, OracleError, OracleResult};
use kerf_generate_api::kpb2::{FrameRequest, FrameResponse};
use kerf_generate_api::posterior::{Capabilities, Clock, Continuity, SessionClosed, SessionOpen};
use kerf_generate_api::{
    Catalog, GenerateError, GenerateRequest, Generation, Generator, ModelList, NamedModel, Sha256,
};
use kerf_model::{FrameAsk, Project};
use kerf_sidecar::CancellationToken;
use std::path::Path;
use std::sync::Arc;

/// Pluggable neural image/video/inpaint generator.
///
/// Bridges what a `generate` line hands a model ([`kerf_generate_api::reads`]: its files, the
/// guides beside the first, and what it reads beside them) to local or remote generative
/// backends without pulling HTTP or server code into the core engine.
pub trait RenderOracle: Send + Sync {
    fn descriptor(&self) -> OracleDescriptor;

    /// List models reachable by this oracle and the inputs each accepts.
    fn models(&self, ctx: &OracleContext) -> OracleResult<ModelList>;

    /// Execute a generation request writing its output artifact to `req.out`.
    fn generate(
        &self,
        req: &GenerateRequest,
        request_file: &Path,
        work_dir: &Path,
        ctx: &OracleContext,
    ) -> OracleResult<()>;
}

/// A render model that makes frames from what the engine draws, spoken to in Posterior v2
/// ([`kerf_generate_api::posterior`]): whichever model it is, the engine hands it the same
/// packets and reads back the same tensors, so another model plugs in with no change here.
pub trait PosteriorOracle: Send + Sync {
    fn descriptor(&self) -> OracleDescriptor;

    /// The models it serves, their modes and chunk sizes, and the tensors each reads.
    fn capabilities(&self, ctx: &OracleContext) -> OracleResult<Capabilities>;

    /// Have the model's side hold `bytes` as a slab, sent only where it does not already.
    fn put_slab(&self, bytes: &[u8], ctx: &OracleContext) -> OracleResult<SlabPut>;

    /// A session of `open`'s model, at its size, its paired references sent as slabs first.
    fn open_session(
        &self,
        open: &SessionOpen,
        ctx: &OracleContext,
    ) -> OracleResult<Box<dyn PosteriorSession + '_>>;

    /// What the model makes of a `.kpb2` file, as a `.kpb2` file: by `model`, or the one it
    /// serves where it serves one.
    fn posterior(
        &self,
        kpb2: &[u8],
        model: Option<&str>,
        ctx: &OracleContext,
    ) -> OracleResult<Vec<u8>>;
}

/// A slab the model's side holds, and whether its bytes were sent for it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlabPut {
    pub sha256: Sha256,
    /// False where the model's side held it already, and no bytes were sent.
    pub sent: bool,
}

/// An open session of a [`PosteriorOracle`]: frames in, frames out, in order.
pub trait PosteriorSession: Send {
    /// The session's id, as the model's side named it.
    fn id(&self) -> &str;

    /// The most frames one [`PosteriorSession::step`] may carry.
    fn chunk_frames(&self) -> u32;

    /// The model's frames for `frames`, one each, in order. A frame the model does not make
    /// answers with its [`FrameResponse::manifest`]'s `error`, and the others are still made.
    fn step(
        &mut self,
        frames: &[FrameRequest],
        ctx: &OracleContext,
    ) -> OracleResult<Vec<FrameResponse>>;

    /// As [`PosteriorSession::step`], each answer handed to `made` as it comes, in the order the
    /// model's side sends them, as many as it sends. An error is a chunk the model's side did
    /// not take. Once it took the chunk, what does not come is for the caller to count as
    /// unanswered, and why the answer ended early is said: none where it came whole.
    fn stream(
        &mut self,
        frames: &[FrameRequest],
        ctx: &OracleContext,
        made: &mut dyn FnMut(FrameResponse),
    ) -> OracleResult<Option<String>> {
        self.step(frames, ctx)?.into_iter().for_each(made);
        Ok(None)
    }

    /// Close it.
    fn close(self: Box<Self>, ctx: &OracleContext) -> OracleResult<SessionClosed>;
}

/// The Stream C clock of frame `current` of `project` in a session whose last frame was
/// `previous`: its time, the time to the next frame, the shot it is of and how fast that plays,
/// and the step it is from the last ([`kerf_model::continuity`]). A frame within no clip that
/// decides a shot is of the sequence's own.
pub fn stream_clock(previous: Option<&FrameAsk>, current: &FrameAsk, project: &Project) -> Clock {
    let reading = kerf_model::continuity(previous, current, project);
    Clock {
        time_flicks: current.time.flicks(),
        dt_flicks: reading.dt.flicks(),
        speed_ratio: reading.speed_ratio,
        shot_id: reading
            .shot
            .as_ref()
            .unwrap_or(&current.sequence)
            .to_string(),
        continuity: match reading.continuity {
            kerf_model::Continuity::Continuous => Continuity::Continuous,
            kerf_model::Continuity::Cut => Continuity::Cut,
            kerf_model::Continuity::Seek => Continuity::Seek,
            kerf_model::Continuity::EditDelta => Continuity::EditDelta,
            kerf_model::Continuity::DragPreview => Continuity::DragPreview,
        },
        transition_alpha: None,
    }
}

/// Adapts any [`kerf_generate_api::Generator`] (e.g. `kerf-generate`'s `Providers`) into a
/// [`RenderOracle`] usable inside [`crate::OracleRegistry`].
pub struct GeneratorRenderOracle<G> {
    id: String,
    name: String,
    kind: OracleBackendKind,
    generator: G,
}

impl<G> GeneratorRenderOracle<G> {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        kind: OracleBackendKind,
        generator: G,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind,
            generator,
        }
    }

    pub fn inner(&self) -> &G {
        &self.generator
    }
}

fn catalog_to_model_list(catalog: &Catalog) -> ModelList {
    let models = catalog
        .models
        .iter()
        .map(|entry| NamedModel {
            name: catalog.name_of(entry),
            spec: entry.spec.clone().unwrap_or_default(),
        })
        .collect();
    ModelList { models }
}

impl<G: Generator + Send + Sync> RenderOracle for GeneratorRenderOracle<G> {
    fn descriptor(&self) -> OracleDescriptor {
        OracleDescriptor {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            deterministic: false,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    fn models(&self, ctx: &OracleContext) -> OracleResult<ModelList> {
        if ctx.is_cancelled() {
            return Err(OracleError::Cancelled);
        }
        Ok(catalog_to_model_list(self.generator.catalog()))
    }

    fn generate(
        &self,
        req: &GenerateRequest,
        request_file: &Path,
        work_dir: &Path,
        ctx: &OracleContext,
    ) -> OracleResult<()> {
        if ctx.is_cancelled() {
            return Err(OracleError::Cancelled);
        }
        // Share the caller's atomic cancellation flag directly so quiet generators or
        // long HTTP polls observe mid-flight cancellation immediately.
        let token = CancellationToken::from_flag(Arc::clone(&ctx.cancel));
        let generation = Generation {
            request: req,
            file: request_file,
            directory: work_dir,
            cancellation: &token,
        };
        let mut on_line = |_line: &str| {};
        self.generator
            .generate(&generation, &mut on_line)
            .map_err(|err| match err {
                GenerateError::Cancelled => OracleError::Cancelled,
                GenerateError::NoModel { .. } => OracleError::Unavailable(err.to_string()),
                other => OracleError::Backend(other.to_string()),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kerf_generate_api::{CatalogModel, HostResult};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    struct MockGenerator {
        catalog: Catalog,
        wait_for_cancel: bool,
        observed_cancel: Arc<AtomicBool>,
    }

    impl Generator for MockGenerator {
        fn catalog(&self) -> &Catalog {
            &self.catalog
        }

        fn generate(
            &self,
            generation: &Generation,
            _on_line: &mut dyn FnMut(&str),
        ) -> HostResult<()> {
            if self.wait_for_cancel {
                for _ in 0..200 {
                    if generation.cancellation.is_cancelled() {
                        self.observed_cancel.store(true, Ordering::SeqCst);
                        return Err(GenerateError::Cancelled);
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
            Ok(())
        }
    }

    #[test]
    fn generator_render_oracle_disambiguates_models_and_propagates_midflight_cancel() {
        let observed = Arc::new(AtomicBool::new(false));
        let catalog = Catalog {
            file: PathBuf::from("generation.json"),
            models: vec![
                CatalogModel {
                    provider: "p1".to_owned(),
                    name: "shared".to_owned(),
                    spec: None,
                    by: "p1".to_owned(),
                },
                CatalogModel {
                    provider: "p2".to_owned(),
                    name: "shared".to_owned(),
                    spec: None,
                    by: "p2".to_owned(),
                },
                CatalogModel {
                    provider: "p1".to_owned(),
                    name: "unique".to_owned(),
                    spec: None,
                    by: "p1".to_owned(),
                },
            ],
            note: None,
        };
        let oracle = GeneratorRenderOracle::new(
            "test.mock_gen",
            "Mock Generator",
            OracleBackendKind::LocalModel,
            MockGenerator {
                catalog,
                wait_for_cancel: true,
                observed_cancel: Arc::clone(&observed),
            },
        );

        let ctx = OracleContext::default();
        let list = oracle.models(&ctx).expect("catalog list succeeds");
        let names: Vec<&str> = list.models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["p1/shared", "p2/shared", "unique"]);

        let cancel_ctx = ctx.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            cancel_ctx.request_cancel();
        });
        let req = GenerateRequest {
            version: kerf_generate_api::REQUEST_VERSION,
            model: "unique".to_owned(),
            prompt: "test".to_owned(),
            guide: None,
            guides: Vec::new(),
            first: None,
            last: None,
            references: Vec::new(),
            seconds: None,
            size: Some([64, 64]),
            seed: None,
            signals: Vec::new(),
            moves: Vec::new(),
            regions: Vec::new(),
            more: Default::default(),
            out: "out.png".to_owned(),
            from: None,
        };
        let err = oracle
            .generate(&req, Path::new("request.json"), Path::new("."), &ctx)
            .expect_err("mid-flight cancellation must abort quiet generator");
        handle.join().expect("canceller thread completes");
        assert!(matches!(err, OracleError::Cancelled));
        assert!(observed.load(Ordering::SeqCst));
    }

    #[test]
    fn a_sessions_clock_is_the_documents() {
        let text = "kerf 1\nproject name=\"t\"\n\
            media a path=\"a.mov\" rate=24 dur=96f video=64x36\n\
            media b path=\"b.mov\" rate=24 dur=96f video=64x36\n\
            sequence s1 rate=24 size=64x36\n  track V1 video\n\
            \x20   clip one media=a src=0f at=0f dur=24f\n\
            \x20   clip two media=b src=48f at=24f dur=24f speed=-1/2\n";
        let project = kerf_lang::parse_document(text, kerf_model::Catalog::builtin())
            .expect("the document reads")
            .project;
        let ask = |frame: i64| FrameAsk {
            sequence: kerf_model::Id::new("s1").expect("an id"),
            time: kerf_model::Rate::FPS_24.time_of(frame),
            revision: 1,
            drag: false,
        };
        let clock = stream_clock(Some(&ask(23)), &ask(24), &project);
        assert_eq!(clock.continuity, Continuity::Cut);
        assert_eq!(clock.shot_id, "two");
        assert_eq!(clock.speed_ratio, -0.5);
        assert_eq!(clock.time_flicks, 24 * 29_400_000);
        assert_eq!(clock.dt_flicks, 29_400_000);
        let clock = stream_clock(Some(&ask(24)), &ask(25), &project);
        assert_eq!(clock.continuity, Continuity::Continuous);
        // Past the last clip no clip decides the shot: it is the sequence's.
        let clock = stream_clock(Some(&ask(47)), &ask(48), &project);
        assert_eq!(
            (clock.continuity, clock.shot_id.as_str()),
            (Continuity::Cut, "s1")
        );
    }
}
