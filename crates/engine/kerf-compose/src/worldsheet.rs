//! A program compiled once from its document, for everything that plays it: the compositor that
//! draws its pictures, playback, and a render.
//!
//! The document (`kerf_model::Project`, as `.kerf` text reads and writes it) is what is authored;
//! a [`CompiledWorldsheet`] is what is executed. It is made from a copy of the document, which it
//! keeps as it was, and nothing in it is written back. Each part is compiled when it is first
//! asked for and then kept, so that whatever asks for it again (a drawing for each pass, the
//! sound a render mixes and the sound playback plays, whether either can be made) is given that
//! same part, not another compiled from the document again:
//!
//! - its sound, as the mixer plans it ([`kerf_audio::Program`]): what playback plays and a render
//!   writes, and what effects that draw a sound track hear of it;
//! - its pictures, as the compositor plans them: each sequence with its tracks and clips, nested
//!   sequences once each, and the media they decode. A drawing of them
//!   ([`crate::Compositor::from_worldsheet`]) adds only what its own options ask.

use crate::draw::Planned;
use crate::ComposeError;
use kerf_model::program::{program_sequence, ProgramError};
use kerf_model::{Catalog, Project, Rate, Sequence, Time};
use std::sync::{Arc, OnceLock};

/// A program's sound as the mixer plans it, with what it leaves out; or why it cannot plan it.
type Heard = Result<(kerf_audio::Program, Vec<kerf_audio::PlanError>), kerf_audio::PlanError>;

/// One sequence of a project compiled for playing: see the [module](self).
pub struct CompiledWorldsheet {
    project: Arc<Project>,
    catalog: Arc<Catalog>,
    /// The program's sequence, by its place in the project.
    sequence: usize,
    heard: OnceLock<Heard>,
    pictures: OnceLock<Result<Planned, ComposeError>>,
}

impl std::fmt::Debug for CompiledWorldsheet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledWorldsheet")
            .field("sequence", &self.sequence().id)
            .finish_non_exhaustive()
    }
}

impl CompiledWorldsheet {
    /// The plan of `sequence` of `project` (its first when `None`), with `catalog`'s effects. It
    /// fails only where there is no such sequence; what of the sequence cannot be played is said
    /// by the part that cannot ([`Self::sound`], [`Self::drawable`]).
    pub fn compile(
        project: &Project,
        catalog: &Catalog,
        sequence: Option<&str>,
    ) -> Result<Self, ProgramError> {
        Self::compile_shared(
            Arc::new(project.clone()),
            Arc::new(catalog.clone()),
            sequence,
        )
    }

    /// [`Self::compile`] of a document and catalog already shared, which it keeps as they are.
    pub fn compile_shared(
        project: Arc<Project>,
        catalog: Arc<Catalog>,
        sequence: Option<&str>,
    ) -> Result<Self, ProgramError> {
        let top = program_sequence(&project, sequence)?;
        let sequence = project
            .sequences
            .iter()
            .position(|other| std::ptr::eq(other, top))
            .expect("the program's sequence is one of the project's");
        Ok(Self {
            project,
            catalog,
            sequence,
            heard: OnceLock::new(),
            pictures: OnceLock::new(),
        })
    }

    /// The document it was compiled from, as it was.
    pub fn project(&self) -> &Arc<Project> {
        &self.project
    }

    /// The catalog its effects were compiled with.
    pub fn catalog(&self) -> &Arc<Catalog> {
        &self.catalog
    }

    /// The program's sequence.
    pub fn sequence(&self) -> &Sequence {
        &self.project.sequences[self.sequence]
    }

    /// The size of the program's frames, made even as a render encodes them.
    pub fn size(&self) -> (u32, u32) {
        kerf_model::program::canvas(self.sequence())
    }

    /// The rate the program's frames are counted at.
    pub fn rate(&self) -> Rate {
        self.sequence().rate
    }

    /// How long the program is.
    pub fn duration(&self) -> Time {
        self.sequence().duration()
    }

    /// The program's sound as a render mixes it: refused, with the first reason, where the mixer
    /// cannot mix any part of it.
    pub fn sound(&self) -> Result<&kerf_audio::Program, &kerf_audio::PlanError> {
        match self.heard() {
            Ok((program, [])) => Ok(program),
            Ok((_, [first, ..])) => Err(first),
            Err(error) => Err(error),
        }
    }

    /// The program's sound as far as the mixer can mix it, and what it leaves out: what effects
    /// that draw a sound track hear, which a fault elsewhere should not silence.
    pub fn heard(
        &self,
    ) -> Result<(&kerf_audio::Program, &[kerf_audio::PlanError]), &kerf_audio::PlanError> {
        self.heard
            .get_or_init(|| {
                kerf_audio::Program::lenient(
                    &self.project,
                    &self.catalog,
                    Some(self.sequence().id.as_str()),
                )
            })
            .as_ref()
            .map(|(program, left)| (program, left.as_slice()))
    }

    /// Whether the compositor can draw the program: why not, where it cannot.
    pub fn drawable(&self) -> Result<(), ComposeError> {
        self.pictures()?.drawable()
    }

    /// The program's pictures as they are planned once for every drawing of them.
    pub(crate) fn pictures(&self) -> Result<&Planned, ComposeError> {
        self.pictures
            .get_or_init(|| {
                let top = self.sequence();
                let heard = self.heard();
                crate::draw::silent_to_effects(top, heard.map(|(_, left)| left));
                let heard = heard.ok().map(|(program, _)| program.clone());
                Planned::new(&self.project, &self.catalog, top, heard)
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}
