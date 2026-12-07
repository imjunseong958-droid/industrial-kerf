//! The feature catalog.
//!
//! Every effect, transition, generator, and intrinsic clip property is a
//! definition here. Validation, the text language, agent documentation, the
//! inspector, and render lowering all read the same definitions, so adding a
//! feature means adding data, not new commands or tools.

use crate::id::Id;
use crate::value::{Param, Rgba, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

#[derive(Clone, Debug, PartialEq)]
pub enum ParamType {
    Number,
    /// A time, held as seconds and written as one (`12f`, `0.5s`): when
    /// something happens in a clip, as a look's hit is.
    Time,
    Bool,
    Text,
    /// A path to a file with one of these extensions, held as text. A
    /// relative path is relative to the project (see `Project::resolve_paths`).
    File(Vec<String>),
    /// A sound track of the clip's sequence, by id, held as text; empty for
    /// none. Effects draw its sound, as an audio spectrum does.
    Sound,
    /// One of the clip's masks, by name, held as text; empty for none.
    /// Effects read its outline, as a stroke or a fill does.
    Mask,
    /// A picture track of the clip's sequence, by id, held as text; empty
    /// for none. Effects read its picture, as After Effects' layer
    /// parameters read another layer.
    Track,
    /// Points, `x,y x,y`, held as text.
    Points,
    /// Moves, `x,y>x,y x,y>x,y`, held as text.
    Moves,
    /// A font's OpenType features to turn on or off, `tnum ss01 -liga salt=2`, held as text
    /// ([`crate::parse_features`]).
    Features,
    Color,
    Enum(Vec<String>),
}

impl ParamType {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Number => "number",
            Self::Time => "time",
            Self::Bool => "bool",
            Self::Text => "text",
            Self::File(_) => "file",
            Self::Track => "track",
            Self::Sound => "sound",
            Self::Mask => "mask",
            Self::Points => "points",
            Self::Moves => "moves",
            // Text to whoever edits it: only what it may hold differs.
            Self::Features => "text",
            Self::Color => "color",
            Self::Enum(_) => "enum",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParamDef {
    pub name: String,
    pub ty: ParamType,
    pub default: Value,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub animatable: bool,
    pub unit: Option<String>,
    pub doc: String,
}

impl ParamDef {
    pub fn number(name: &str, default: f64) -> Self {
        Self::new(name, ParamType::Number, Value::Number(default), true)
    }

    /// A time in seconds.
    pub fn time(name: &str, default: f64) -> Self {
        Self::new(name, ParamType::Time, Value::Number(default), false)
    }

    pub fn toggle(name: &str, default: bool) -> Self {
        Self::new(name, ParamType::Bool, Value::Bool(default), false)
    }

    pub fn text(name: &str, default: &str) -> Self {
        Self::new(name, ParamType::Text, Value::Text(default.into()), false)
    }

    /// Cage handles ([`crate::handles`]), held as text: the one text keyframes may animate,
    /// each key the handles at its time.
    pub fn handles(name: &str) -> Self {
        Self::new(name, ParamType::Text, Value::Text(String::new()), true)
    }

    pub fn points(name: &str) -> Self {
        Self::new(name, ParamType::Points, Value::Text(String::new()), false)
    }

    pub fn features(name: &str) -> Self {
        Self::new(name, ParamType::Features, Value::Text(String::new()), false)
    }

    pub fn moves(name: &str) -> Self {
        Self::new(name, ParamType::Moves, Value::Text(String::new()), false)
    }

    pub fn track(name: &str) -> Self {
        Self::new(name, ParamType::Track, Value::Text(String::new()), false)
    }

    pub fn sound(name: &str) -> Self {
        Self::new(name, ParamType::Sound, Value::Text(String::new()), false)
    }

    pub fn mask(name: &str) -> Self {
        Self::new(name, ParamType::Mask, Value::Text(String::new()), false)
    }

    pub fn file(name: &str, extensions: &[&str]) -> Self {
        let extensions = extensions.iter().map(|e| (*e).to_owned()).collect();
        Self::new(
            name,
            ParamType::File(extensions),
            Value::Text(String::new()),
            false,
        )
    }

    pub fn color(name: &str, default: Rgba) -> Self {
        Self::new(name, ParamType::Color, Value::Color(default), true)
    }

    pub fn choice(name: &str, options: &[&str]) -> Self {
        Self::new(
            name,
            ParamType::Enum(options.iter().map(|o| (*o).to_owned()).collect()),
            Value::Enum(options[0].to_owned()),
            false,
        )
    }

    fn new(name: &str, ty: ParamType, default: Value, animatable: bool) -> Self {
        Self {
            name: name.to_owned(),
            ty,
            default,
            min: None,
            max: None,
            animatable,
            unit: None,
            doc: String::new(),
        }
    }

    pub fn range(mut self, min: f64, max: f64) -> Self {
        self.min = Some(min);
        self.max = Some(max);
        self
    }

    pub fn unit(mut self, unit: &str) -> Self {
        self.unit = Some(unit.to_owned());
        self
    }

    pub fn doc(mut self, doc: &str) -> Self {
        self.doc = doc.to_owned();
        self
    }

    /// One that holds a single value for the clip: no keyframes and no expression.
    pub fn still(mut self) -> Self {
        self.animatable = false;
        self
    }

    /// Check a value's type and range.
    pub fn check_value(&self, value: &Value) -> Result<(), String> {
        match (&self.ty, value) {
            (ParamType::Number | ParamType::Time, Value::Number(number)) => {
                if !number.is_finite() {
                    return Err(format!("`{}` must be a finite number", self.name));
                }
                if self.min.is_some_and(|min| *number < min)
                    || self.max.is_some_and(|max| *number > max)
                {
                    return Err(format!(
                        "`{}` = {number} is outside {}..{}",
                        self.name,
                        self.min.unwrap_or(f64::NEG_INFINITY),
                        self.max.unwrap_or(f64::INFINITY)
                    ));
                }
                Ok(())
            }
            // A time may name a marker of the clip's sequence, to land on it.
            (ParamType::Time, Value::Text(marker)) => Id::new(marker).map(|_| ()).map_err(|_| {
                format!(
                    "`{}` expects a time or a marker's id, not `{marker}`",
                    self.name
                )
            }),
            (ParamType::Enum(options), Value::Enum(choice)) => {
                if options.contains(choice) {
                    Ok(())
                } else {
                    Err(format!(
                        "`{}` must be one of {}, not `{choice}`",
                        self.name,
                        options.join(", ")
                    ))
                }
            }
            (ParamType::Points, Value::Text(text)) => crate::path::parse_points(text)
                .map(|_| ())
                .map_err(|problem| format!("`{}`: {problem}", self.name)),
            (ParamType::Moves, Value::Text(text)) => crate::path::parse_moves(text)
                .map(|_| ())
                .map_err(|problem| format!("`{}`: {problem}", self.name)),
            (ParamType::Features, Value::Text(text)) => crate::features::parse_features(text)
                .map(|_| ())
                .map_err(|problem| format!("`{}`: {problem}", self.name)),
            (ParamType::Bool, Value::Bool(_))
            | (
                ParamType::Text
                | ParamType::File(_)
                | ParamType::Track
                | ParamType::Sound
                | ParamType::Mask,
                Value::Text(_),
            )
            | (ParamType::Color, Value::Color(_)) => Ok(()),
            _ => Err(format!("`{}` expects a {}", self.name, self.ty.name())),
        }
    }

    /// Check a static or animated parameter.
    pub fn check(&self, param: &Param) -> Result<(), String> {
        match param {
            Param::Static(value) => self.check_value(value),
            Param::Animated(keys) => {
                if !self.animatable {
                    return Err(format!("`{}` cannot be animated", self.name));
                }
                if keys.is_empty() {
                    return Err(format!("`{}` has an empty keyframe list", self.name));
                }
                if keys.windows(2).any(|pair| pair[0].at >= pair[1].at) {
                    return Err(format!(
                        "`{}` keyframes must be in strictly increasing time order",
                        self.name
                    ));
                }
                keys.iter().try_for_each(|key| {
                    self.check_value(&key.value)?;
                    // A text held still may hold anything. Keyframed it is cage handles, and
                    // each key has to read, to blend with the next and to print as one word.
                    match (&self.ty, &key.value) {
                        (ParamType::Text, Value::Text(text)) => crate::handles::parse_key(text)
                            .map(|_| ())
                            .map_err(|problem| format!("`{}`: {problem}", self.name)),
                        _ => Ok(()),
                    }
                })
            }
            Param::Expr(_) if self.ty != ParamType::Number => Err(format!(
                "`{}` is a {}, and an expression gives a number",
                self.name,
                self.ty.name()
            )),
            Param::Expr(_) if !self.animatable => {
                Err(format!("`{}` cannot be animated", self.name))
            }
            Param::Expr(_) => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FxKind {
    Effect,
    Transition,
    Generator,
}

impl FxKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Effect => "effect",
            Self::Transition => "transition",
            Self::Generator => "generator",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Domain {
    Video,
    Audio,
}

impl Domain {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }
}

/// The part of the editor a definition belongs to, which is also where its
/// code lives or will live: `crates/<area>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Area {
    /// Cutting: transitions, sound, and the tools around the edit.
    Edit,
    /// Grading.
    Color,
    /// What moves and what is drawn: generators, titles, transforms, looks.
    Motion,
    /// Keys, mattes, blurs, distortions, light, and repair.
    Vfx,
    /// What an editor once took a picture to a photo editor for.
    Image,
}

impl Area {
    pub const ALL: [Self; 5] = [
        Self::Edit,
        Self::Color,
        Self::Motion,
        Self::Vfx,
        Self::Image,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Color => "color",
            Self::Motion => "motion",
            Self::Vfx => "vfx",
            Self::Image => "image",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|area| area.name() == text)
    }
}

/// Where a definition's code came from, for the places that still run
/// effects their own way: the graph, playback of plain cuts, and the editor's
/// previews. The compositor does not ask: it finds every effect by id
/// (`kerf_draw::effect::PictureEffect`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Engine {
    /// Lowered into the render graph.
    #[default]
    Graph,
    /// Run on the clip's source pixels before the clip is placed, as a
    /// raster effect from EffectCraft.
    Raster,
    /// Drawn by Kerf's own renderer alone (`kerf-fx`), as the transitions
    /// carried from FilmCraft are.
    Kerf,
    /// A look (`crate::look`), expanded into built-ins before drawing.
    Look,
}

impl Engine {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Graph => "graph",
            Self::Raster => "raster",
            Self::Kerf => "kerf",
            Self::Look => "look",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FxDef {
    pub id: Id,
    pub kind: FxKind,
    pub domain: Domain,
    /// Where the definition is listed, such as `Color Correction`.
    pub category: String,
    pub engine: Engine,
    pub params: Vec<ParamDef>,
    pub doc: String,
    /// The version documents name it by (`blur.gaussian@1`). It goes up
    /// when the same parameters draw a different picture.
    pub version: u32,
    /// The oldest version whose documents it still reads; they are drawn
    /// as `version` draws.
    pub reads_from: u32,
}

/// The numbers of an outline, as `shape` and `shape.outline` both say them.
fn figure_params(def: FxDef) -> FxDef {
    use ParamDef as P;
    def.param(P::choice(
        "kind",
        &["rect", "ellipse", "polygon", "star", "path"],
    ))
    .param(
        P::number("width", 0.3)
            .range(0.0, 100.0)
            .unit("frame heights"),
    )
    .param(
        P::number("height", 0.3)
            .range(0.0, 100.0)
            .unit("frame heights"),
    )
    .param(
        P::number("round", 0.0)
            .range(0.0, 10.0)
            .unit("frame heights")
            .doc("A rect's corners."),
    )
    .param(
        P::number("sides", 5.0)
            .range(2.0, 200.0)
            .doc("A polygon's sides, or a star's points."),
    )
    .param(
        P::number("inner", 0.5)
            .range(0.0, 1.0)
            .doc("How far out a star's inner corners are."),
    )
    .param(P::points("points").doc("A path's points, in frame heights from the clip's center."))
    .param(P::toggle("smooth", false).doc("A path through its points in a curve."))
}

impl FxDef {
    /// The area this definition belongs to, from its kind and the group its
    /// id starts with.
    pub fn area(&self) -> Area {
        if self.domain == Domain::Audio || self.kind == FxKind::Transition {
            return Area::Edit;
        }
        if self.kind == FxKind::Generator {
            return match self.id.as_str() {
                "adjustment" => Area::Edit,
                _ => Area::Motion,
            };
        }
        if self.id.as_str().starts_with("look.grade.") {
            return Area::Color;
        }
        match self.id.as_str().split('.').next().unwrap_or_default() {
            "color" | "channel" => Area::Color,
            "image" => Area::Image,
            "blur" | "distort" | "key" | "light" | "matte" | "noise" | "stylize" | "time"
            | "vr" => Area::Vfx,
            "generate" | "look" | "mesh" | "perspective" | "shape" | "text" | "transform" => {
                Area::Motion
            }
            _ => Area::Edit,
        }
    }

    pub fn new(id: &str, kind: FxKind, domain: Domain, doc: &str) -> Self {
        Self {
            id: Id::new(id).expect(
                "definitions are made from the bundled tables and from looks, whose ids are valid",
            ),
            kind,
            domain,
            category: String::new(),
            engine: Engine::Graph,
            params: Vec::new(),
            doc: doc.to_owned(),
            version: 1,
            reads_from: 1,
        }
    }

    pub fn param(mut self, param: ParamDef) -> Self {
        self.params.push(param);
        self
    }

    pub fn category(mut self, category: &str) -> Self {
        self.category = category.to_owned();
        self
    }

    /// Set the version, and the oldest version it still reads.
    pub fn version(mut self, version: u32, reads_from: u32) -> Self {
        self.version = version;
        self.reads_from = reads_from;
        self
    }

    /// Whether a document naming `version` can use this definition.
    pub fn reads(&self, version: u32) -> Result<(), String> {
        if version > self.version {
            Err(format!(
                "`{}@{version}` is newer than this Kerf, which has `{}@{}`",
                self.id, self.id, self.version
            ))
        } else if version < self.reads_from {
            Err(format!(
                "`{}@{version}` is no longer read; this Kerf has `{}@{}`",
                self.id, self.id, self.version
            ))
        } else {
            Ok(())
        }
    }

    pub fn find(&self, name: &str) -> Option<&ParamDef> {
        self.params.iter().find(|param| param.name == name)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Catalog {
    fx: BTreeMap<Id, FxDef>,
    /// The looks defined, by id and version.
    looks: BTreeMap<(Id, u32), crate::look::Look>,
    video_props: Vec<ParamDef>,
    audio_props: Vec<ParamDef>,
    mask_props: Vec<ParamDef>,
}

impl Catalog {
    pub fn new(video_props: Vec<ParamDef>, audio_props: Vec<ParamDef>) -> Self {
        Self {
            fx: BTreeMap::new(),
            looks: BTreeMap::new(),
            video_props,
            audio_props,
            mask_props: mask_props(),
        }
    }

    /// Add a definition. Generator parameters share the clip's `set`
    /// namespace, so they may not reuse an intrinsic property name.
    pub fn define(&mut self, def: FxDef) -> Result<(), String> {
        if self.fx.contains_key(&def.id) {
            return Err(format!("`{}` is already defined", def.id));
        }
        if def.kind == FxKind::Generator
            && let Some(clash) = def
                .params
                .iter()
                .find(|param| self.prop(def.domain, &param.name).is_some())
        {
            return Err(format!(
                "generator `{}` parameter `{}` clashes with a clip property",
                def.id, clash.name
            ));
        }
        self.fx.insert(def.id.clone(), def);
        Ok(())
    }

    pub fn fx(&self, id: &str) -> Option<&FxDef> {
        self.fx.get(id)
    }

    pub fn all(&self) -> impl Iterator<Item = &FxDef> {
        self.fx.values()
    }

    pub fn props(&self, domain: Domain) -> &[ParamDef] {
        match domain {
            Domain::Video => &self.video_props,
            Domain::Audio => &self.audio_props,
        }
    }

    pub fn prop(&self, domain: Domain, name: &str) -> Option<&ParamDef> {
        self.props(domain).iter().find(|param| param.name == name)
    }

    /// A mask's properties besides its outline and mode.
    pub fn mask_props(&self) -> &[ParamDef] {
        &self.mask_props
    }

    pub fn mask_prop(&self, name: &str) -> Option<&ParamDef> {
        self.mask_props.iter().find(|param| param.name == name)
    }

    /// The built-in effects and the looks bundled with Kerf.
    ///
    /// Immutable process-wide baseline; project-local looks are layered onto this
    /// per project via [`Catalog::with_looks`] and [`crate::look::ProjectCatalog`].
    pub fn builtin() -> &'static Self {
        Self::bundled()
    }

    /// The built-in effects and the looks bundled with Kerf.
    pub fn bundled() -> &'static Self {
        static BUNDLED: OnceLock<Catalog> = OnceLock::new();
        BUNDLED.get_or_init(builtin_catalog)
    }

    /// Shared `Arc` view of the bundled catalog, reused across projects with no custom looks.
    pub fn bundled_arc() -> Arc<Self> {
        static BUNDLED_ARC: OnceLock<Arc<Catalog>> = OnceLock::new();
        Arc::clone(BUNDLED_ARC.get_or_init(|| Arc::new(Self::bundled().clone())))
    }

    /// Build a scoped catalog layering `looks` (a project's local looks) on top of the
    /// bundled catalog, without mutating any process-global state or leaking memory.
    /// A look that does not check, or claims an id and version another look has, is an
    /// error that names both.
    pub fn with_looks(looks: Vec<crate::look::Look>) -> Result<Arc<Self>, String> {
        if looks.is_empty() {
            return Ok(Self::bundled_arc());
        }
        let mut catalog = Self::bundled().clone();
        for look in looks {
            catalog.define_look(look)?;
        }
        Ok(Arc::new(catalog))
    }

    /// Add a look: it checks against the built-in effects, and lists as an
    /// effect or transition of its own. Versions of one look sit side by
    /// side; the catalog lists the newest.
    pub fn define_look(&mut self, look: crate::look::Look) -> Result<(), String> {
        look.check(self).map_err(|error| error.to_string())?;
        let key = (look.id.clone(), look.version);
        if let Some(other) = self.looks.get(&key) {
            return Err(format!(
                "`{}@{}` is defined twice: in {} and in {}",
                look.id, look.version, other.source, look.source
            ));
        }
        match self.fx.get(&look.id) {
            Some(def) if def.engine != Engine::Look => {
                return Err(format!(
                    "{}: `{}` is a built-in effect",
                    look.source, look.id
                ));
            }
            Some(def) => {
                let oldest = def.reads_from.min(look.version);
                if look.version > def.version {
                    let mut newest = look.def(self);
                    newest.reads_from = oldest;
                    self.fx.insert(look.id.clone(), newest);
                } else if let Some(def) = self.fx.get_mut(&look.id) {
                    def.reads_from = oldest;
                }
            }
            None => {
                self.fx.insert(look.id.clone(), look.def(self));
            }
        }
        self.looks.insert(key, look);
        Ok(())
    }

    /// The look `id` at `version`, if it is one.
    pub fn look(&self, id: &str, version: u32) -> Option<&crate::look::Look> {
        let id = Id::new(id).ok()?;
        self.looks.get(&(id, version))
    }

    /// Every look defined, every version.
    pub fn looks(&self) -> impl Iterator<Item = &crate::look::Look> {
        self.looks.values()
    }
}

/// The looks bundled with Kerf: ordinary look files.
const BUNDLED_LOOKS: &[(&str, &str)] = &[
    (
        "grade-teal-warm.kerflook",
        include_str!("../looks/grade-teal-warm.kerflook"),
    ),
    (
        "grade-night-exterior.kerflook",
        include_str!("../looks/grade-night-exterior.kerflook"),
    ),
    (
        "grade-golden-dusk.kerflook",
        include_str!("../looks/grade-golden-dusk.kerflook"),
    ),
    (
        "grade-steel-blue.kerflook",
        include_str!("../looks/grade-steel-blue.kerflook"),
    ),
    (
        "grade-hard-sun.kerflook",
        include_str!("../looks/grade-hard-sun.kerflook"),
    ),
    (
        "grade-faded-print.kerflook",
        include_str!("../looks/grade-faded-print.kerflook"),
    ),
    (
        "grade-silver-retention.kerflook",
        include_str!("../looks/grade-silver-retention.kerflook"),
    ),
    (
        "grade-cross-processed.kerflook",
        include_str!("../looks/grade-cross-processed.kerflook"),
    ),
    (
        "grade-warm-negative.kerflook",
        include_str!("../looks/grade-warm-negative.kerflook"),
    ),
    (
        "grade-neutral-mono.kerflook",
        include_str!("../looks/grade-neutral-mono.kerflook"),
    ),
    (
        "grade-hard-mono.kerflook",
        include_str!("../looks/grade-hard-mono.kerflook"),
    ),
    (
        "grade-sepia.kerflook",
        include_str!("../looks/grade-sepia.kerflook"),
    ),
    (
        "grade-cold-mono.kerflook",
        include_str!("../looks/grade-cold-mono.kerflook"),
    ),
    (
        "grade-lift-shadows.kerflook",
        include_str!("../looks/grade-lift-shadows.kerflook"),
    ),
    (
        "grade-protect-highlights.kerflook",
        include_str!("../looks/grade-protect-highlights.kerflook"),
    ),
    (
        "grade-half-saturation.kerflook",
        include_str!("../looks/grade-half-saturation.kerflook"),
    ),
    (
        "grade-boost-vibrance.kerflook",
        include_str!("../looks/grade-boost-vibrance.kerflook"),
    ),
    (
        "grade-legal-range.kerflook",
        include_str!("../looks/grade-legal-range.kerflook"),
    ),
    ("film.kerflook", include_str!("../looks/film.kerflook")),
    (
        "flash-cut.kerflook",
        include_str!("../looks/flash-cut.kerflook"),
    ),
    ("flash.kerflook", include_str!("../looks/flash.kerflook")),
    ("noir.kerflook", include_str!("../looks/noir.kerflook")),
    ("pop-in.kerflook", include_str!("../looks/pop-in.kerflook")),
    ("shake.kerflook", include_str!("../looks/shake.kerflook")),
    (
        "slow-push.kerflook",
        include_str!("../looks/slow-push.kerflook"),
    ),
    ("whip.kerflook", include_str!("../looks/whip.kerflook")),
    ("whip-2.kerflook", include_str!("../looks/whip-2.kerflook")),
    ("wobble.kerflook", include_str!("../looks/wobble.kerflook")),
    (
        "zoom-pulse.kerflook",
        include_str!("../looks/zoom-pulse.kerflook"),
    ),
    (
        "zoom-through.kerflook",
        include_str!("../looks/zoom-through.kerflook"),
    ),
    (
        "zoom-through@2.kerflook",
        include_str!("../looks/zoom-through@2.kerflook"),
    ),
    (
        "flip-motion.kerflook",
        include_str!("../looks/flip-motion.kerflook"),
    ),
    (
        "spin-3d.kerflook",
        include_str!("../looks/spin-3d.kerflook"),
    ),
    (
        "spinback-3d.kerflook",
        include_str!("../looks/spinback-3d.kerflook"),
    ),
    (
        "pop-motion.kerflook",
        include_str!("../looks/pop-motion.kerflook"),
    ),
    (
        "pull-motion.kerflook",
        include_str!("../looks/pull-motion.kerflook"),
    ),
    (
        "spin-motion.kerflook",
        include_str!("../looks/spin-motion.kerflook"),
    ),
    (
        "spring-motion.kerflook",
        include_str!("../looks/spring-motion.kerflook"),
    ),
    (
        "travel-motion.kerflook",
        include_str!("../looks/travel-motion.kerflook"),
    ),
    (
        "stretch.kerflook",
        include_str!("../looks/stretch.kerflook"),
    ),
    ("frame.kerflook", include_str!("../looks/frame.kerflook")),
];

fn mask_props() -> Vec<ParamDef> {
    vec![
        ParamDef::number("feather", 0.0)
            .range(0.0, 10_000.0)
            .unit("pixels")
            .doc("How far the edge softens, in picture pixels."),
        ParamDef::number("opacity", 1.0)
            .range(0.0, 1.0)
            .doc("How much the mask counts, 0 to 1."),
        ParamDef::number("expansion", 0.0)
            .range(-10_000.0, 10_000.0)
            .unit("pixels")
            .doc("Grows (or, negative, shrinks) the outline, in picture pixels."),
    ]
}

fn builtin_catalog() -> Catalog {
    use ParamDef as P;
    let video_props = vec![
        P::number("x", 0.0)
            .range(-10.0, 10.0)
            .unit("frame widths")
            .doc(
                "Clip center from the frame center; positive moves right.",
            ),
        P::number("y", 0.0)
            .range(-10.0, 10.0)
            .unit("frame heights")
            .doc("Clip center from the frame center; positive moves down."),
        P::text("path", "").doc(
            "A motion path: a smooth curve through `x,y x,y …`, in the units of x and y, added to them.",
        ),
        P::number("along", 0.0)
            .range(0.0, 1.0)
            .doc("How far along `path` the clip is, by distance; animate it to move."),
        P::toggle("orient", false).doc("Turn the clip to face the way `path` heads."),
        P::toggle("three_d", false).doc("Place the clip in depth, seen by the sequence's camera."),
        P::number("z", 0.0)
            .range(-1000.0, 1000.0)
            .unit("frame heights")
            .doc("With `three_d`, how far away the clip is; negative comes toward the viewer."),
        P::number("depth", 0.0)
            .range(0.0, 100.0)
            .unit("frame heights")
            .doc("With `three_d`, a solid that deep behind the clip, in its picture's outline."),
        P::number("bevel", 0.0)
            .range(0.0, 50.0)
            .unit("frame heights")
            .doc("With `depth`, its edges cut back this far at each face."),
        P::choice("bevel_profile", &["flat", "round"])
            .doc("With `bevel`, a 45-degree cut or a curve."),
        P::number("rotate_x", 0.0)
            .range(-36000.0, 36000.0)
            .unit("degrees")
            .doc("With `three_d`, tipped about the line across its middle."),
        P::number("rotate_y", 0.0)
            .range(-36000.0, 36000.0)
            .unit("degrees")
            .doc("With `three_d`, turned about the line down its middle."),
        P::choice("physics", &["none", "dynamic", "static"])
            .doc("With `three_d` or `gen=mesh@1`, join rigid-body simulation."),
        P::number("mass", 1.0)
            .range(0.01, 10_000.0)
            .doc("With `physics=dynamic`, mass of the rigid body."),
        P::number("restitution", 0.4)
            .range(0.0, 1.0)
            .doc("With `physics`, bounciness on contact."),
        P::number("friction", 0.35)
            .range(0.0, 2.0)
            .doc("With `physics`, Coulomb friction on contact."),
        P::number("world_gravity", 1.8)
            .range(-100.0, 100.0)
            .unit("frame heights a second a second")
            .doc("With `physics=dynamic`, downward gravity of the sequence's simulation world."),
        P::number("vel_x", 0.0)
            .range(-100.0, 100.0)
            .unit("frame heights a second")
            .doc("With `physics=dynamic`, initial velocity to the right."),
        P::number("vel_y", 0.0)
            .range(-100.0, 100.0)
            .unit("frame heights a second")
            .doc("With `physics=dynamic`, initial velocity downward."),
        P::number("vel_z", 0.0)
            .range(-100.0, 100.0)
            .unit("frame heights a second")
            .doc("With `physics=dynamic`, initial velocity away from the camera."),
        P::number("linear_drag", 0.0)
            .range(0.0, 50.0)
            .doc("With `physics=dynamic`, air damping slowing velocity over time."),
        P::number("pin_distance", 0.0)
            .range(0.0, 100.0)
            .unit("frame heights")
            .doc("With `physics=dynamic`, rod length pinning the body to its parent (or a pivot above it)."),
        P::number("scale", 1.0)
            .range(0.0, 100.0)
            .unit("×")
            .doc("Uniform scale, of a picture already fit inside the frame: at 1 all of it shows, and one of another shape than the frame fills it only above 1."),
        P::number("scale_x", 1.0)
            .range(-100.0, 100.0)
            .unit("×")
            .doc("Additional horizontal scale; negative flips."),
        P::number("scale_y", 1.0)
            .range(-100.0, 100.0)
            .unit("×")
            .doc("Additional vertical scale; negative flips."),
        P::number("rotation", 0.0)
            .range(-36000.0, 36000.0)
            .unit("degrees")
            .doc("Clockwise rotation about the anchor."),
        P::number("skew", 0.0)
            .range(-85.0, 85.0)
            .unit("degrees")
            .doc("Slants the clip about its anchor."),
        P::number("skew_axis", 0.0)
            .range(-36000.0, 36000.0)
            .unit("degrees")
            .doc("Which way `skew` slants: at 0 its sides lean, at 90 its top and bottom."),
        P::number("shutter", 0.0)
            .range(0.0, 720.0)
            .unit("degrees")
            .doc(
                "Motion blur: smears it over where it goes while a shutter open this many degrees \
                 is, about its frame; 180 is film's. Not in depth.",
            ),
        P::number("anchor_x", 0.0)
            .range(-10.0, 10.0)
            .unit("clip widths")
            .doc("Pivot offset from the clip center."),
        P::number("anchor_y", 0.0)
            .range(-10.0, 10.0)
            .unit("clip heights")
            .doc("Pivot offset from the clip center."),
        P::number("crop_l", 0.0)
            .range(0.0, 1.0)
            .unit("fraction")
            .doc("Fraction of the source removed from the left."),
        P::number("crop_r", 0.0)
            .range(0.0, 1.0)
            .unit("fraction")
            .doc("Fraction of the source removed from the right."),
        P::number("crop_t", 0.0)
            .range(0.0, 1.0)
            .unit("fraction")
            .doc("Fraction of the source removed from the top."),
        P::number("crop_b", 0.0)
            .range(0.0, 1.0)
            .unit("fraction")
            .doc("Fraction of the source removed from the bottom."),
        P::number("border", 0.0)
            .range(0.0, 1.0)
            .unit("clip heights")
            .doc("A border of `border_color` around the clip, this far past its edge."),
        P::color("border_color", Rgba::WHITE).doc("Its `border`'s color."),
        P::choice("border_mode", &["frame", "outline"])
            .doc("`frame` puts a rectangular card behind the crop; `outline` wraps the clip's mask or alpha contour via a signed distance field."),
        P::number("roughness", 1.0)
            .range(0.0, 1.0)
            .doc("With `three_d`, microfacet surface roughness: 0 is mirror-smooth, 1 is matte diffuse."),
        P::number("metallic", 0.0)
            .range(0.0, 1.0)
            .doc("With `three_d`, conductor factor: 0 is dielectric, 1 is metal reflecting its own color."),
        P::number("emissive", 0.0)
            .range(0.0, 20.0)
            .doc("With `three_d`, linear HDR self-emission multiplier added after lighting."),
        P::number("cel_bands", 0.0)
            .range(0.0, 12.0)
            .doc("With `three_d`, quantizes direct light into this many smoothstep cel-shading bands (0 disables)."),
        P::number("ink", 0.0)
            .range(0.0, 0.1)
            .unit("frame heights")
            .doc("With `three_d`, outer silhouette and differential-geometry normal-crease anime ink contour width."),
        P::color("ink_color", Rgba::rgb(30, 22, 38))
            .doc("Color of the 3D `ink` contour."),
        P::number("opacity", 1.0)
            .range(0.0, 1.0)
            .doc("Layer opacity."),
        P::choice(
            "blend",
            &[
                "normal",
                "add",
                "multiply",
                "screen",
                "overlay",
                "darken",
                "lighten",
                "difference",
            ],
        )
        .doc("How it combines with what is beneath it."),
        P::toggle("filmed", false)
            .doc("A model films it: its sequence, laid over the take, leaves it clear."),
        P::text("prompt", "").doc("Its words to a model, where a guide shows it."),
    ];
    let audio_props = vec![
        P::number("gain", 0.0)
            .range(-96.0, 24.0)
            .unit("dB")
            .doc("Clip gain."),
        P::number("pan", 0.0)
            .range(-1.0, 1.0)
            .doc("Stereo position; -1 is left, 1 is right."),
    ];
    let mut catalog = Catalog::new(video_props, audio_props);
    let definitions = [
        FxDef::new(
            "color.basic",
            FxKind::Effect,
            Domain::Video,
            "Primary color correction.",
        )
        .category("Color Correction")
        .param(P::number("exposure", 0.0).range(-3.0, 3.0).unit("stops"))
        .param(P::number("contrast", 1.0).range(0.0, 4.0))
        .param(P::number("brightness", 0.0).range(-1.0, 1.0))
        .param(P::number("saturation", 1.0).range(0.0, 4.0))
        .param(
            P::number("temperature", 0.0)
                .range(-1000.0, 1000.0)
                .unit("K"),
        )
        .param(P::number("tint", 0.0).range(-1.0, 1.0))
        .param(P::number("gamma", 1.0).range(0.1, 10.0))
        .param(P::number("highlights", 0.0).range(-1.0, 1.0))
        .param(P::number("shadows", 0.0).range(-1.0, 1.0))
        .param(P::number("vibrance", 0.0).range(-1.0, 1.0))
        .param(
            P::number("mix", 1.0)
                .range(0.0, 1.0)
                .doc("Blend with the uncorrected image."),
        ),
        FxDef::new(
            "blur.gaussian",
            FxKind::Effect,
            Domain::Video,
            "Gaussian blur.",
        )
        .category("Blur & Sharpen")
        .param(P::number("radius", 4.0).range(0.0, 500.0).unit("px")),
        {
            let mut bloom = FxDef::new(
                "stylize.bloom",
                FxKind::Effect,
                Domain::Video,
                "Physically-based multiscale HDR optical bloom with veiling glare, Karis firefly suppression, and optional anamorphic lens streak.",
            )
            .category("Stylize")
            .param(
                P::number("threshold", 0.85)
                    .range(0.0, 10.0)
                    .doc("Linear HDR luminance threshold above which highlights bloom."),
            )
            .param(
                P::number("knee", 0.5)
                    .range(0.0, 1.0)
                    .doc("Soft-knee transition width around `threshold`."),
            )
            .param(
                P::number("intensity", 0.8)
                    .range(0.0, 5.0)
                    .doc("Additive bloom gain."),
            )
            .param(
                P::number("radius", 24.0)
                    .range(0.0, 200.0)
                    .unit("px")
                    .doc("Base optical halo spread in pixels."),
            )
            .param(
                P::number("scatter", 0.65)
                    .range(0.0, 0.95)
                    .doc("Veiling-glare multi-octave decay controlling core-to-skirt ratio."),
            )
            .param(
                P::number("anamorphic", 0.0)
                    .range(0.0, 1.0)
                    .doc("Horizontal cinema lens streak stretch (0 = circular, 1 = wide streak)."),
            )
            .param(P::color("tint", Rgba::WHITE).doc("Optical bloom chromatic tint."));
            bloom.engine = Engine::Kerf;
            bloom
        },
        {
            let mut kfx = FxDef::new(
                "kernel.fx",
                FxKind::Effect,
                Domain::Video,
                "Programmable pure kernel (CPU/GPU/AD E-Graph fused). Write Kerf Kernel DSL in `code` or pick a standard-library kernel in `stdlib` (e.g. `optics.depth_fog`, `optics.chromatic`, `optics.velocity_blur`, `grade.filmic`). On a `gen=camera` clip, reads 3D scene `depth`, `normal`, and `velocity` AOVs directly.",
            )
            .category("Kernel")
            .param(
                P::text("stdlib", "")
                    .doc("Standard-library kernel id (e.g. `optics.depth_fog`, `optics.chromatic`, `grade.filmic`). Ignored when `code` is non-empty."),
            )
            .param(
                P::text("code", "")
                    .doc("Inline Kerf Kernel DSL expression returning `vec4` (RGBA) or `vec3` (RGB)."),
            )
            .param(P::number("p0", 0.0).doc("User parameter 0 (animatable)."))
            .param(P::number("p1", 0.0).doc("User parameter 1 (animatable)."))
            .param(P::number("p2", 0.0).doc("User parameter 2 (animatable)."))
            .param(P::number("p3", 0.0).doc("User parameter 3 (animatable)."))
            .param(P::number("p4", 0.0).doc("User parameter 4 (animatable)."))
            .param(P::number("p5", 0.0).doc("User parameter 5 (animatable)."))
            .param(P::number("p6", 0.0).doc("User parameter 6 (animatable)."))
            .param(P::number("p7", 0.0).doc("User parameter 7 (animatable)."))
            .param(P::color("c0", Rgba::WHITE).doc("Primary tint/color parameter `c0`."))
            .param(P::color("c1", Rgba::BLACK).doc("Secondary color parameter `c1`."))
            .param(P::number("mix", 1.0).range(0.0, 1.0).doc("Dry/wet blend weight."));
            kfx.engine = Engine::Kerf;
            kfx
        },
        {
            let mut ktr = FxDef::new(
                "kernel.transition",
                FxKind::Transition,
                Domain::Video,
                "Programmable binary transition mixing outgoing `a` and incoming `b` by progress `u` (0..1) via inline `code` or `stdlib` (e.g. `transition.radial_wave`, `transition.luma_wipe`, `transition.whip_blur`).",
            )
            .category("Kernel")
            .param(
                P::text("stdlib", "transition.dissolve")
                    .doc("Standard-library transition kernel id (used when `code` is empty)."),
            )
            .param(
                P::text("code", "")
                    .doc("Inline Kerf Kernel DSL expression combining `a`, `b`, and progress `u`."),
            )
            .param(P::number("p0", 0.0).doc("User parameter 0."))
            .param(P::number("p1", 0.0).doc("User parameter 1."))
            .param(P::number("p2", 0.0).doc("User parameter 2."))
            .param(P::number("p3", 0.0).doc("User parameter 3."))
            .param(P::number("p4", 0.0).doc("User parameter 4."))
            .param(P::number("p5", 0.0).doc("User parameter 5."))
            .param(P::number("p6", 0.0).doc("User parameter 6."))
            .param(P::number("p7", 0.0).doc("User parameter 7."))
            .param(P::color("c0", Rgba::WHITE).doc("Primary color parameter `c0`."))
            .param(P::color("c1", Rgba::BLACK).doc("Secondary color parameter `c1`."));
            ktr.engine = Engine::Kerf;
            ktr
        },
        FxDef::new(
            "audio.eq3",
            FxKind::Effect,
            Domain::Audio,
            "Three-band equalizer.",
        )
        .category("Audio")
        .param(P::number("low", 0.0).range(-24.0, 24.0).unit("dB"))
        .param(P::number("mid", 0.0).range(-24.0, 24.0).unit("dB"))
        .param(P::number("high", 0.0).range(-24.0, 24.0).unit("dB")),
        FxDef::new(
            "audio.eq",
            FxKind::Effect,
            Domain::Audio,
            "Channel EQ: low cut and presence at 3 kHz.",
        )
        .category("Audio")
        .param(
            P::number("lowcut_hz", 0.0)
                .range(0.0, 300.0)
                .unit("Hz")
                .doc("0 is off."),
        )
        .param(P::number("presence_db", 0.0).range(-12.0, 12.0).unit("dB")),
        FxDef::new(
            "audio.limiter",
            FxKind::Effect,
            Domain::Audio,
            "Peak limiter.",
        )
        .category("Audio")
        .param(P::number("limit_db", -1.0).range(-12.0, 0.0).unit("dBFS"))
        .param(P::number("release_ms", 50.0).range(10.0, 1000.0).unit("ms")),
        FxDef::new(
            "audio.compressor",
            FxKind::Effect,
            Domain::Audio,
            "Evens out loudness: what rises over the threshold is brought down by the ratio.",
        )
        .category("Audio")
        .param(P::number("threshold_db", -18.0).range(-60.0, 0.0).unit("dBFS"))
        .param(P::number("ratio", 3.0).range(1.0, 20.0))
        .param(P::number("attack_ms", 20.0).range(0.5, 500.0).unit("ms"))
        .param(P::number("release_ms", 200.0).range(10.0, 2000.0).unit("ms"))
        .param(P::number("makeup_db", 0.0).range(0.0, 24.0).unit("dB")),
        FxDef::new(
            "audio.gate",
            FxKind::Effect,
            Domain::Audio,
            "Closes on what falls under the threshold: room noise between words.",
        )
        .category("Audio")
        .param(P::number("threshold_db", -40.0).range(-80.0, 0.0).unit("dBFS"))
        .param(P::number("ratio", 4.0).range(1.0, 20.0))
        .param(P::number("attack_ms", 10.0).range(0.5, 500.0).unit("ms"))
        .param(P::number("release_ms", 200.0).range(10.0, 2000.0).unit("ms")),
        FxDef::new(
            "audio.deesser",
            FxKind::Effect,
            Domain::Audio,
            "Softens sharp s sounds in speech.",
        )
        .category("Audio")
        .param(P::number("amount", 0.5).range(0.0, 1.0)),
        FxDef::new(
            "audio.denoise",
            FxKind::Effect,
            Domain::Audio,
            "Takes a steady noise down: hiss, hum, air conditioning.",
        )
        .category("Audio")
        .param(P::number("reduction_db", 12.0).range(0.0, 60.0).unit("dB"))
        .param(
            P::number("noise_db", -40.0)
                .range(-80.0, -20.0)
                .unit("dBFS")
                .doc("How loud the noise is; what it says decides what counts as noise."),
        ),
        FxDef::new(
            "audio.delay",
            FxKind::Effect,
            Domain::Audio,
            "Echoes of the sound.",
        )
        .category("Audio")
        .param(P::number("time_ms", 300.0).range(1.0, 5000.0).unit("ms"))
        .param(
            P::number("feedback", 0.4)
                .range(0.0, 0.9)
                .doc("How loud each echo is against the last."),
        )
        .param(P::number("mix", 0.5).range(0.0, 1.0)),
        FxDef::new(
            "audio.reverb",
            FxKind::Effect,
            Domain::Audio,
            "A room around the sound, from close reflections.",
        )
        .category("Audio")
        .param(
            P::number("size", 0.5)
                .range(0.0, 1.0)
                .doc("How large the room sounds."),
        )
        .param(P::number("mix", 0.3).range(0.0, 1.0)),
        FxDef::new(
            "dissolve",
            FxKind::Transition,
            Domain::Video,
            "Cross dissolve.",
        )
        .category("Transition"),
        FxDef::new(
            "dip",
            FxKind::Transition,
            Domain::Video,
            "Fade through a color.",
        )
        .category("Transition")
        .param(P::color("color", Rgba::BLACK)),
        {
            let mut stack = FxDef::new(
                crate::look::STACK,
                FxKind::Transition,
                Domain::Video,
                "Both clips show across the cut, the incoming one over the outgoing: what a look's transition draws on.",
            )
            .category("Transition");
            stack.engine = Engine::Kerf;
            stack
        },
        FxDef::new("wipe", FxKind::Transition, Domain::Video, "Linear wipe.")
            .category("Transition")
            .param(P::number("angle", 0.0).range(0.0, 360.0).unit("degrees"))
            .param(P::number("softness", 0.0).range(0.0, 1.0)),
        FxDef::new(
            "crossfade",
            FxKind::Transition,
            Domain::Audio,
            "Audio crossfade.",
        )
        .category("Transition")
        .param(P::choice("curve", &["equal-power", "linear"])),
        FxDef::new(
            "solid",
            FxKind::Generator,
            Domain::Video,
            "A solid color frame.",
        )
        .category("Generate")
        .param(P::color("color", Rgba::BLACK)),
        FxDef::new(
            "title",
            FxKind::Generator,
            Domain::Video,
            "A line of text. `reveal` animates it by character or word, from the `from_` look.",
        )
        .category("Generate")
        .param(P::text("text", ""))
        .param(
            P::number("reveal", 1.0)
                .range(0.0, 1.0)
                .doc("How far in it has come; animate it."),
        )
        .param(P::choice("reveal_by", &["char", "word"]))
        .param(
            P::number("reveal_soft", 3.0)
                .range(0.01, 1000.0)
                .doc("How many come in at once."),
        )
        .param(
            P::number("from_x", 0.0)
                .range(-100.0, 100.0)
                .unit("frame heights"),
        )
        .param(
            P::number("from_y", 0.0)
                .range(-100.0, 100.0)
                .unit("frame heights"),
        )
        .param(P::number("from_scale", 1.0).range(0.0, 100.0))
        .param(P::number("from_rotation", 0.0).range(-36000.0, 36000.0).unit("degrees"))
        .param(P::number("from_opacity", 0.0).range(0.0, 1.0))
        .param(P::text("font", "sans-serif"))
        .param(
            P::number("weight", 0.0)
                .range(0.0, 1000.0)
                .still()
                .doc("The face by weight: 100 thin, 400 regular, 700 bold, 900 black; 0 is `style`'s or the font's own."),
        )
        .param(P::text("style", "").doc("The face by its style name (`look` `font`), e.g. `Black Italic`, or `italic`."))
        .param(
            P::number("wght", 0.0)
                .range(0.0, 1000.0)
                .doc("A variable font's axes (`look` `font`); 0 is the font's own."),
        )
        .param(P::number("wdth", 0.0).range(0.0, 1000.0))
        .param(P::number("slnt", 0.0).range(-90.0, 90.0))
        .param(P::number("opsz", 0.0).range(0.0, 1000.0))
        .param(P::number("ital", 0.0).range(0.0, 1.0))
        // No doc: the reference an agent reads is at its budget, and says what one looks like.
        .param(P::features("features"))
        .param(
            P::number("size", 0.08)
                .range(0.005, 1.0)
                .unit("frame heights"),
        )
        .param(P::color("color", Rgba::WHITE))
        .param(P::color("outline", Rgba::BLACK).doc("An edge around its letters, under them."))
        .param(
            P::number("outline_width", 0.0)
                .range(0.0, 1.0)
                .unit("frame heights")
                .doc("How far `outline` reaches past the letters; 0 is none."),
        )
        .param(P::choice("align", &["center", "left", "right"])),
        FxDef::new(
            "sound",
            FxKind::Generator,
            Domain::Video,
            "A sound track: how loud at each pitch as bars, or its wave as a line.",
        )
        .category("Generate")
        .param(P::sound("track"))
        .param(P::choice("kind", &["spectrum", "waveform"]))
        .param(
            P::number("width", 1.0)
                .range(0.0, 100.0)
                .unit("frame heights"),
        )
        .param(
            P::number("height", 0.25)
                .range(0.0, 100.0)
                .unit("frame heights"),
        )
        .param(
            P::number("bars", 48.0)
                .range(2.0, 512.0)
                .doc("A spectrum's bars, or the points a wave's line goes through."),
        )
        .param(P::color("color", Rgba::WHITE))
        .param(
            P::number("line", 0.006)
                .range(0.0, 1.0)
                .unit("frame heights")
                .doc("How thick a wave's line is."),
        )
        .param(
            P::number("window", 0.1)
                .range(0.005, 5.0)
                .unit("seconds")
                .doc("How much of the sound about the frame it draws."),
        ),
        FxDef::new(
            "adjustment",
            FxKind::Generator,
            Domain::Video,
            "Applies its effects to every layer beneath it.",
        )
        .category("Utility"),
        figure_params(FxDef::new(
            "shape",
            FxKind::Generator,
            Domain::Video,
            "A shape, filled and stroked. Its stroke can be trimmed, to draw itself on, and tapered.",
        ))
        .category("Generate")
        .param(P::toggle("closed", true).doc("Whether a path joins up and fills."))
        .param(
            P::number("offset", 0.0)
                .range(-10.0, 10.0)
                .unit("frame heights")
                .doc("Grows it; a negative shrinks it."),
        )
        .param(P::color("fill", Rgba::WHITE))
        .param(
            P::choice(
                "fill_kind",
                &[
                    "solid",
                    "linear",
                    "radial",
                    "corners",
                    "checker",
                    "grid",
                    "dots",
                    "triangles",
                ],
            )
            .doc(
                "What fills it: `fill` alone; `fill` at the fill's start blended to `fill_2` at its \
                 end, along the line between (`linear`) or out from the start (`radial`); `fill` \
                 to `fill_4` at the corners of the box around it, top left, top right, bottom \
                 left, bottom right (`corners`); squares of `fill` and `fill_2` (`checker`); \
                 lines of `fill` on `fill_2` (`grid`); staggered polka dots of `fill` on `fill_2` \
                 (`dots`); or scattered geometric triangles of `fill`/`fill_3` on `fill_2` \
                 (`triangles`).",
            ),
        )
        .param(P::color("fill_2", Rgba::BLACK))
        .param(P::color("fill_3", Rgba::BLACK))
        .param(P::color("fill_4", Rgba::BLACK))
        .param(
            P::number("fill_start_x", 0.0)
                .range(-100.0, 100.0)
                .unit("frame heights")
                .doc("From its center: where a blend starts, and where a checker's or a grid's lines cross."),
        )
        .param(
            P::number("fill_start_y", -0.5)
                .range(-100.0, 100.0)
                .unit("frame heights"),
        )
        .param(
            P::number("fill_end_x", 0.0)
                .range(-100.0, 100.0)
                .unit("frame heights")
                .doc("From its center: where a blend ends."),
        )
        .param(
            P::number("fill_end_y", 0.5)
                .range(-100.0, 100.0)
                .unit("frame heights"),
        )
        .param(
            P::number("fill_cell", 0.1)
                .range(0.0, 100.0)
                .unit("frame heights")
                .doc("A checker's squares, and how far apart a grid's lines are."),
        )
        .param(
            P::number("fill_line", 0.004)
                .range(0.0, 100.0)
                .unit("frame heights")
                .doc("How wide a grid's lines are, or the motif radius for `dots` and `triangles`."),
        )
        .param(P::color("stroke", Rgba::WHITE))
        .param(
            P::number("stroke_width", 0.0)
                .range(0.0, 10.0)
                .unit("frame heights"),
        )
        .param(
            P::number("trim_start", 0.0)
                .range(0.0, 1.0)
                .doc("Where along its length the stroke starts."),
        )
        .param(
            P::number("trim_end", 1.0)
                .range(0.0, 1.0)
                .doc("Where along its length the stroke ends; animate it to draw on."),
        )
        .param(
            P::number("trim_offset", 0.0)
                .range(-100.0, 100.0)
                .doc("The trimmed part moved along the length."),
        )
        .param(
            P::number("taper_start", 0.0)
                .range(0.0, 1.0)
                .doc("How much of the stroke widens from nothing."),
        )
        .param(
            P::number("taper_end", 0.0)
                .range(0.0, 1.0)
                .doc("How much of the stroke narrows to nothing."),
        )
        .param(P::choice("align", &["center", "left", "right"]).doc(
            "The side of it at `x`, which it turns and scales about, as a title's text: \
             `left` lines its left edge up with a left-aligned title at the same `x`.",
        )),
        figure_params(FxDef::new(
            crate::SHAPE_OUTLINE,
            FxKind::Effect,
            Domain::Video,
            "Shape Outline: another outline on a `gen=shape` clip, combined with what comes before it, for a hole, a part added, or what overlaps. It is part of the shape rather than a filter on its picture.",
        ))
        .category("Generate")
        .param(P::choice(
            "mode",
            &["add", "subtract", "intersect", "difference"],
        ))
        .param(
            P::number("x", 0.0)
                .range(-100.0, 100.0)
                .unit("frame heights")
                .doc("From the clip's center."),
        )
        .param(
            P::number("y", 0.0)
                .range(-100.0, 100.0)
                .unit("frame heights")
                .doc("From the clip's center."),
        )
        .param(
            P::number("rotation", 0.0)
                .range(-36000.0, 36000.0)
                .unit("degrees"),
        ),
        FxDef::new(
            "particles",
            FxKind::Generator,
            Domain::Video,
            "Particles from a point or an area, the same every time.",
        )
        .category("Generate")
        .param(P::number("rate", 50.0).range(0.0, 100_000.0).unit("a second"))
        .param(P::number("life", 1.5).range(0.01, 600.0).unit("seconds"))
        .param(
            P::number("velocity", 0.4)
                .range(0.0, 1000.0)
                .unit("frame heights a second"),
        )
        .param(P::number("vary", 0.3).range(0.0, 1.0).doc("How much velocity differs."))
        .param(
            P::number("direction", -90.0)
                .range(-36000.0, 36000.0)
                .unit("degrees")
                .doc("The way they leave, clockwise from right; -90 is up."),
        )
        .param(P::number("spread", 60.0).range(0.0, 360.0).unit("degrees"))
        .param(
            P::number("gravity", 0.0)
                .range(-1000.0, 1000.0)
                .unit("frame heights a second a second")
                .doc("Pulling down; negative floats up."),
        )
        .param(
            P::number("drag", 0.0)
                .range(0.0, 50.0)
                .doc("Air resistance slowing particles over time."),
        )
        .param(
            P::number("bounce", 0.0)
                .range(0.0, 1.0)
                .doc("How much speed particles keep when bouncing off the floor; 0 disables floor bounce."),
        )
        .param(
            P::number("floor", 0.5)
                .range(-10.0, 10.0)
                .unit("frame heights")
                .doc("Floor distance below the emitter's center when bounce is above 0."),
        )
        .param(
            P::number("turbulence", 0.0)
                .range(0.0, 100.0)
                .unit("frame heights a second a second")
                .doc("Divergence-free curl wind stirring particles."),
        )
        .param(
            P::number("size", 0.01)
                .range(0.0, 10.0)
                .unit("frame heights"),
        )
        .param(
            P::number("size_end", 0.01)
                .range(0.0, 10.0)
                .unit("frame heights"),
        )
        .param(P::color("color", Rgba::WHITE))
        .param(P::color("color_end", Rgba { a: 0, ..Rgba::WHITE }))
        .param(
            P::number("soft", 0.5)
                .range(0.0, 1.0)
                .doc("How much of each fades to its edge."),
        )
        .param(
            P::number("area_width", 0.0)
                .range(0.0, 100.0)
                .unit("frame heights")
                .doc("How wide an area they are born in."),
        )
        .param(
            P::number("area_height", 0.0)
                .range(0.0, 100.0)
                .unit("frame heights"),
        )
        .param(P::number("seed", 1.0).range(0.0, 1_000_000.0)),
        FxDef::new(
            "camera",
            FxKind::Generator,
            Domain::Video,
            "What `three_d` clips are seen through: the topmost showing, from its `x`, `y`, `z`. By default a clip at z=0 looks as in 2D.",
        )
        .category("Utility")
        .param(P::number("pan", 0.0).range(-3600.0, 3600.0).unit("degrees"))
        .param(P::number("tilt", 0.0).range(-3600.0, 3600.0).unit("degrees"))
        .param(P::number("roll", 0.0).range(-3600.0, 3600.0).unit("degrees"))
        .param(
            P::number("fov", 40.0)
                .range(1.0, 170.0)
                .unit("degrees")
                .doc("Field of view down the frame; smaller zooms in."),
        )
        .param(
            P::number("focus", 0.0)
                .range(-1000.0, 1000.0)
                .unit("frame heights")
                .doc("The `z` that is sharp."),
        )
        .param(
            P::number("aperture", 0.0)
                .range(0.0, 1.0)
                .unit("frame heights")
                .doc("Blur for depth of field, far from `focus`; 0 is none."),
        )
        .param(
            P::toggle("geodesic", false).doc(
                "Interpolate camera pose between keyframes along shortest SE(3) geodesics instead of per-axis Euler angles.",
            ),
        )
        .param(
            P::toggle("cubic", false).doc("With `geodesic=true`, use a C² cubic spline on SE(3)."),
        )
        .param(
            P::text("look_at", "").doc(
                "Clip id in depth to aim the camera at; `pan`, `tilt`, and `roll` offset from that line of sight.",
            ),
        )
        .param(P::choice(
            "framing",
            &["none", "ecu", "closeup", "mcu", "medium", "full", "wide"],
        ))
        .param(P::number("headroom", 0.10).range(0.0, 0.45))
        .param(P::number("frame_x", 0.0).range(-0.45, 0.45))
        .param(P::text("avoid", "")),
        FxDef::new(
            "light",
            FxKind::Generator,
            Domain::Video,
            "Lights `three_d` clips: `x`, `y`, and `z` are where a point light is, or which way a directional one shines. With none showing, they show as they are.",
        )
        .category("Utility")
        .param(P::choice(
            "kind",
            &["point", "ambient", "directional", "environment", "sh"],
        ))
        .param(P::text("image", "").doc("With `kind=environment`, the track wrapped all around."))
        .param(
            P::text("sh_coeffs", "")
                .doc("With `kind=sh`, 27 linear RGB Order-2 SH coeffs (r0..8, g0..8, b0..8)."),
        )
        .param(P::color("color", Rgba::WHITE))
        .param(P::number("intensity", 1.0).range(0.0, 100.0))
        .param(
            P::number("shadow", 0.0)
                .range(0.0, 1.0)
                .doc("How much other `three_d` clips block; 0 is none."),
        )
        .param(
            P::number("size", 0.0)
                .range(0.0, 90.0)
                .doc("Softens shadows: a point light's width in frame heights, a directional one's in degrees; 0 is hard."),
        ),
        FxDef::new(
            "mesh",
            FxKind::Generator,
            Domain::Video,
            "A solid thing for a guide, with every side it has: a box, a ball, a cylinder on its end, or a glTF `file`'s mesh. It is in depth without `three_d`, its middle at the clip's `x`, `y`, `z`; lights light it.",
        )
        .category("Generate")
        .param(P::choice(
            "kind",
            &["box", "ball", "cylinder", "car", "human", "room"],
        ))
        .param(
            P::number("width", 0.25)
                .range(0.0, 100.0)
                .unit("frame heights"),
        )
        .param(
            P::number("height", 0.25)
                .range(0.0, 100.0)
                .unit("frame heights"),
        )
        .param(
            P::number("length", 0.25)
                .range(0.0, 100.0)
                .unit("frame heights")
                .doc("How far back it goes."),
        )
        .param(P::color("color", Rgba::WHITE))
        .param(P::file("file", &["glb", "gltf"]).doc(
            "A glTF file's mesh in place of `kind`: `height` tall, a color a part, or its own colors, unlit.",
        ))
        .param(P::text("animation", "").doc(
            "One of the file's animations, by name or number from 0.",
        ))
        .param(
            P::number("seconds", 0.0)
                .doc("How far into it, in place of the clip's time."),
        )
        .param(P::toggle("loop", true))
        .param(
            P::choice("past_end", &["default", "loop", "hold", "extrapolate", "rest"])
                .doc("Past end: `extrapolate` continues velocity, `rest` decelerates."),
        )
        .param(
            P::text("parts", "").doc(
                "Per-part speeds (`arms=0.5 legs=1.5 turn=0`, groups or node names); foot-grounded SE(3) root.",
            ),
        )
        .param(P::text("morphs", "").doc("Morph target weights (`name=1` or `0=0.8`), scaled by `morph_weight`."))
        .param(
            P::number("morph_weight", 1.0)
                .range(-4.0, 4.0)
                .doc("Animatable scale on `morphs`."),
        )
        .param(
            P::choice("unlit", &["auto", "true", "false"])
                .doc("Override shading (`true` unlit, `false` PBR)."),
        )
        .param(
            P::handles("handles").doc(
                "Joint overrides (`id:dx,dy,dz[,rx,ry,rz]`), space-separated; keyed, `;`-joined: `{0f:0:0,0,0 12f:0:0.1,0,0;top:0,0.2,0:ease}`.",
            ),
        )
        .param(P::toggle("geodesic", false).doc("SE(3) geodesic pose interpolation."))
        .param(P::toggle("cubic", false).doc("With `geodesic=true`, C² cubic SE(3) spline.")),
        FxDef::new(
            "null",
            FxKind::Generator,
            Domain::Video,
            "Draws nothing; clips parent to it to move together.",
        )
        .category("Utility"),
        FxDef::new(
            crate::SIGNAL,
            FxKind::Generator,
            Domain::Video,
            "Draws nothing; its `value` over time is handed to a model by a recipe's `generate … signal=<clip>`, to say when what the prompt asks for happens, and how much.",
        )
        .category("Utility")
        .param(
            P::number(crate::SIGNAL_VALUE, 0.0)
                .range(0.0, 1.0)
                .doc("0 is none of it and 1 all of it; keyframe it."),
        ),
    ];
    for definition in definitions
        .into_iter()
        .chain(table_definitions(RASTER_EFFECTS, Engine::Raster))
        .chain(table_definitions(TRANSITIONS, Engine::Kerf))
        .chain(table_definitions(EFFECTS, Engine::Kerf))
        .chain(table_definitions(IMAGE_EFFECTS, Engine::Kerf))
    {
        catalog
            .define(definition)
            .expect("compiled-in definitions: a clash fails any test that builds this catalog");
    }
    for (name, text) in BUNDLED_LOOKS {
        let look = crate::look::read(text, name).unwrap_or_else(|error| panic!("{error}"));
        catalog
            .define_look(look)
            .unwrap_or_else(|error| panic!("{error}"));
    }
    catalog
}

/// The raster effects Kerf carries from EffectCraft, generated by `kerf-fx`.
const RASTER_EFFECTS: &str = include_str!("raster_effects.tsv");

/// The transitions Kerf's renderer draws, carried from FilmCraft.
const TRANSITIONS: &str = include_str!("transitions.tsv");

/// The video effects Kerf's renderer draws, carried from FilmCraft and
/// generated by `kerf-fx`.
const EFFECTS: &str = include_str!("effects.tsv");

/// The image area's effects, drawn by `crates/compute/kerf-image`.
const IMAGE_EFFECTS: &str = include_str!("image_effects.tsv");

/// Effects and transitions Kerf no longer has: EffectCraft's that were
/// never carried, and those cut since.
const RETIRED: &str = include_str!("retired.tsv");

/// What to use instead of `id`, an effect or transition Kerf no longer
/// has: a catalog reference (`blur.gaussian@1`), words, or
/// nothing (`""`). `None` for an id Kerf never had.
pub fn retired(id: &str) -> Option<&'static str> {
    RETIRED
        .lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| {
            let (retired, instead) = line.split_once('\t').unwrap_or((line, ""));
            (retired == id).then_some(instead)
        })
}

/// The name in `names` nearest `wanted`, if a slip of a letter or two could have made it.
pub fn nearest<'a>(wanted: &str, names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let most = (wanted.chars().count() / 3).clamp(1, 3);
    names
        .into_iter()
        .map(|name| (edits_between(wanted, name), name))
        .filter(|(edits, _)| *edits <= most)
        .min()
        .map(|(_, name)| name)
}

/// Suggest the closest parameter/property/keyword name from `names` for a hallucinated or
/// misspelled `wanted` identifier.
///
/// Combines Levenshtein edit distance with `snake_case` token-prefix overlap and common domain
/// synonyms (`fill_to` -> `fill_2`, `fill_gap` -> `fill_cell`, `dot_radius` -> `fill_line`).
pub fn suggest_param<'a>(
    wanted: &str,
    names: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let candidates: Vec<&'a str> = names.into_iter().collect();
    if candidates.is_empty() || wanted.trim().is_empty() {
        return None;
    }
    let w_low = wanted.trim().to_ascii_lowercase();
    if let Some(&exact) = candidates.iter().find(|n| n.eq_ignore_ascii_case(&w_low)) {
        return Some(exact);
    }
    let w_tokens: Vec<&str> = w_low
        .split(['_', '-', '.'])
        .filter(|s| !s.is_empty())
        .collect();
    let synonym_match = |a: &str, b: &str| -> bool {
        const GROUPS: &[&[&str]] = &[
            &["to", "2", "end", "second", "alt", "b"],
            &["from", "1", "start", "first", "a"],
            &["gap", "cell", "spacing", "step", "pitch", "grid", "tile"],
            &["line", "radius", "dot", "stroke", "thickness", "motif", "r"],
            &["fill", "bg", "background", "color"],
            &["rot", "rotation", "angle"],
            &["pos", "position", "offset"],
            &["dur", "duration", "len", "length"],
            &["alpha", "opacity"],
            &["size", "scale", "height", "width"],
            &["target", "look", "aim", "focus"],
            &["frame", "framing", "shot"],
        ];
        GROUPS
            .iter()
            .any(|group| group.contains(&a) && group.contains(&b))
    };

    let mut best: Option<(i32, usize, &'a str)> = None;
    for &cand in &candidates {
        let c_low = cand.to_ascii_lowercase();
        let edits = edits_between(&w_low, &c_low);
        let max_edits = (w_low.chars().count().max(c_low.chars().count()) / 2).clamp(2, 4);
        let c_tokens: Vec<&str> = c_low
            .split(['_', '-', '.'])
            .filter(|s| !s.is_empty())
            .collect();

        // Higher score = better match.
        let mut score: i32 = 0;
        if edits <= (w_low.chars().count() / 3).clamp(1, 3) {
            score += 40 - (edits as i32) * 10;
        } else if edits <= max_edits {
            score += 20 - (edits as i32) * 4;
        }
        // Shared leading token (e.g. `fill_` in `fill_gap` vs `fill_cell`).
        if !w_tokens.is_empty() && !c_tokens.is_empty() && w_tokens[0] == c_tokens[0] {
            score += 22;
        }
        // Exact token overlaps and domain synonym overlaps across tokens.
        let mut matched_tokens = 0usize;
        for wt in &w_tokens {
            if c_tokens.contains(wt) {
                score += 14;
                matched_tokens += 1;
            } else if c_tokens.iter().any(|ct| synonym_match(wt, ct)) {
                score += 24;
                matched_tokens += 1;
            } else if c_tokens
                .iter()
                .any(|ct| edits_between(wt, ct) <= 1 && wt.len().min(ct.len()) >= 2)
            {
                score += 12;
                matched_tokens += 1;
            }
        }
        if matched_tokens == w_tokens.len() && w_tokens.len() == c_tokens.len() {
            score += 20;
        }
        // Substring bonus for abbreviations like `opac` -> `opacity` (user typed a prefix of candidate).
        if w_low.len() >= 3 && c_low.starts_with(&w_low) {
            score += 18;
        }
        // Minimum threshold prevents unrelated suggestions.
        if score >= 24 {
            let key = (score, usize::MAX - edits, cand);
            if best.is_none_or(|b| key.0 > b.0 || (key.0 == b.0 && key.1 > b.1)) {
                best = Some(key);
            }
        }
    }
    best.map(|(_, _, cand)| cand)
}

/// How many letters to change, add, or take away to make one word the other, whatever their case.
fn edits_between(first: &str, second: &str) -> usize {
    let second: Vec<char> = second.chars().flat_map(char::to_lowercase).collect();
    let mut row: Vec<usize> = (0..=second.len()).collect();
    for (across, letter) in first.chars().flat_map(char::to_lowercase).enumerate() {
        let mut previous = row[0];
        row[0] = across + 1;
        for (down, other) in second.iter().enumerate() {
            let cost = previous + usize::from(letter != *other);
            previous = row[down + 1];
            row[down + 1] = cost.min(previous + 1).min(row[down] + 1);
        }
    }
    row[second.len()]
}

/// Why `id` names no `kind` (`effect`, `transition`) in the catalog: it is
/// unknown, or retired, with what to use instead.
pub fn unknown(kind: &str, id: &str) -> String {
    match retired(id) {
        None => {
            let wanted = match kind {
                "effect" => Some(FxKind::Effect),
                "transition" => Some(FxKind::Transition),
                "generator" => Some(FxKind::Generator),
                _ => None,
            };
            let names = Catalog::builtin()
                .all()
                .filter(|fx| wanted.is_none_or(|kind| fx.kind == kind))
                .map(|fx| fx.id.as_str());
            match nearest(id, names) {
                Some(near) => format!("unknown {kind} `{id}`; did you mean `{near}`?"),
                None => format!(
                    "unknown {kind} `{id}`; `look` with `effects` finds one by what it does"
                ),
            }
        }
        Some("") => format!("Kerf no longer has the {kind} `{id}`"),
        Some(instead) if instead.contains(' ') => {
            format!("Kerf no longer has the {kind} `{id}`; use {instead} instead")
        }
        Some(instead) => {
            format!("Kerf no longer has the {kind} `{id}`; use `{instead}` instead")
        }
    }
}

/// Read a definition table: an `effect` or `transition` line (id,
/// category, name, when to use it, the version when it is not 1, and the
/// oldest version it still reads when that is not the version itself) per
/// definition, then a tab-indented line per parameter (type, name, default,
/// `min..max`, `option|option`, or a file's `extension|extension`, unit,
/// label). `#` lines are comments.
/// Every definition is drawn by `engine`.
fn table_definitions(text: &str, engine: Engine) -> Vec<FxDef> {
    let mut definitions: Vec<FxDef> = Vec::new();
    for line in text
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let fields: Vec<&str> = line.split('\t').collect();
        let kind = match fields[0] {
            "effect" => Some(FxKind::Effect),
            "transition" => Some(FxKind::Transition),
            _ => None,
        };
        if let Some(kind) = kind {
            let doc = match fields.get(4).filter(|guidance| !guidance.is_empty()) {
                Some(guidance) => format!("{}: {guidance}", fields[3]),
                None => format!("{}.", fields[3]),
            };
            let mut def = FxDef::new(fields[1], kind, Domain::Video, &doc).category(fields[2]);
            if let Some(version) = fields.get(5) {
                // A version that replaced another definition under the id, or
                // that draws the same parameters differently and still reads
                // the documents of the older ones.
                let version = version
                    .parse()
                    .expect("the bundled tables write versions as whole numbers");
                let oldest = fields.get(6).map_or(version, |oldest| {
                    oldest
                        .parse()
                        .expect("the bundled tables write versions as whole numbers")
                });
                def = def.version(version, oldest);
            }
            def.engine = engine;
            definitions.push(def);
            continue;
        }
        let [_, ty, name, default, constraint, unit, label] = fields[..] else {
            panic!("malformed raster parameter line `{line}`");
        };
        let param = match ty {
            "number" => {
                let param = ParamDef::number(name, parse_number(default));
                match constraint.split_once("..") {
                    Some((min, max)) => param.range(parse_number(min), parse_number(max)),
                    None => param,
                }
            }
            "bool" => ParamDef::toggle(name, default == "true"),
            "text" => ParamDef::text(name, default),
            "track" => ParamDef::track(name),
            "sound" => ParamDef::sound(name),
            "mask" => ParamDef::mask(name),
            "points" => ParamDef::points(name),
            "moves" => ParamDef::moves(name),
            "file" => {
                let mut param = ParamDef::file(name, &constraint.split('|').collect::<Vec<_>>());
                param.default = Value::Text(default.to_owned());
                param
            }
            "color" => ParamDef::color(
                name,
                Rgba::parse(default).expect("the bundled tables write colors as #rrggbb[aa]"),
            ),
            "enum" => {
                let options: Vec<&str> = constraint.split('|').collect();
                let mut param = ParamDef::choice(name, &options);
                param.default = Value::Enum(default.to_owned());
                param
            }
            other => panic!("unknown raster parameter type `{other}`"),
        };
        let param = if unit.is_empty() {
            param
        } else {
            param.unit(unit)
        };
        definitions
            .last_mut()
            .expect("in the bundled tables, a parameter line follows its effect's")
            .params
            .push(param.doc(label));
    }
    definitions
}

fn parse_number(text: &str) -> f64 {
    text.parse()
        .unwrap_or_else(|_| panic!("`{text}` is not a number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_defaults_satisfy_their_own_constraints() {
        let catalog = Catalog::builtin();
        let defs = catalog.all().flat_map(|fx| fx.params.iter());
        let props = catalog
            .props(Domain::Video)
            .iter()
            .chain(catalog.props(Domain::Audio));
        for param in defs.chain(props) {
            param.check_value(&param.default).unwrap();
        }
    }

    #[test]
    fn retired_ids_say_what_replaced_them() {
        let catalog = Catalog::builtin();
        for line in RETIRED.lines().filter(|line| !line.starts_with('#')) {
            let (id, instead) = line.split_once('\t').unwrap_or((line, ""));
            assert!(catalog.fx(id).is_none(), "{id} is retired and listed");
            if let Some((replacement, version)) =
                instead.split_once('@').filter(|_| !instead.contains(' '))
            {
                let def = catalog
                    .fx(replacement)
                    .unwrap_or_else(|| panic!("{id}: {replacement}"));
                assert_eq!(version, def.version.to_string(), "{id}");
            }
        }
        assert_eq!(
            unknown("effect", "stylize.glow"),
            "Kerf no longer has the effect `stylize.glow`; use the prompt and references of the shot's recipe instead"
        );
        // One cut since, whose work a clip's own properties do.
        assert_eq!(
            unknown("effect", "transform.spin"),
            "Kerf no longer has the effect `transform.spin`; use keyframes on the clip's `rotation` instead"
        );
        assert_eq!(
            unknown("effect", "stylize.emboss"),
            "Kerf no longer has the effect `stylize.emboss`"
        );
        // One cut for being how a shot looks, a look made of such, and one a plain blur does.
        for id in ["light.glint", "look.vhs"] {
            assert_eq!(
                unknown("effect", id),
                format!("Kerf no longer has the effect `{id}`; use the prompt and references of the shot's recipe instead")
            );
        }
        assert_eq!(
            unknown("effect", "blur.camera"),
            "Kerf no longer has the effect `blur.camera`; use `blur.gaussian@1` instead"
        );
        assert_eq!(
            unknown("effect", "nope"),
            "unknown effect `nope`; `look` with `effects` finds one by what it does"
        );
    }
}
