//! What an agent is told of the tools, and what each is given: the compact Turn-0 guide,
//! action-space tool descriptions, and typed input schemas (with full observation/workflow
//! manuals loaded on demand via `look(help="<topic>")` or `kerf://manual/<topic>`).

use super::{MAX_LOOK_FRAMES, MAX_SHEET_FRAMES};
use crate::{McpCode, McpError, ToolAnnotations};
use kerf_lang::reference_compact;
use kerf_model::Catalog;
use kerf_skills::Skill;
use schemars::generate::SchemaSettings;
use schemars::transform::RecursiveTransform;
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;

const GUIDE: &str = "You edit video in Kerf. A project is a `.kerf` text document \
(annotated with clip ends and source outs). Change it with edit scripts in the language below.

## Tools (built-in kernel)
- `look`: read project state, footage index/transcript/contact sheets/frames, G-buffer passes \
(`clay`/`depth`/`relative`/`normals`/`motion`/`ids`), numeric scopes, loudness, speech `cuts`, \
`shows`/`stands`, `eye`, `track`, `sync`, `mesh`, shot `graph`/`takes`/`follows`/`placed`/`held`, \
`proxy` (`autoBlock`), `direct`, `matchGrade`, effects/fonts/presets, plus on-demand `skill` playbooks and \
`help` manuals.
- `edit`: run one edit script atomically as a reviewable proposal (returns diff, check findings, \
`snapped` edge/speech adjustments, and before/after preview sheets). Supports `extend`, `revise`, \
`forward`, `restoreTake`, `carry`, `cast`, `scopes`, and `.kerfpreset` save/apply.
- `synth`: zero-model Rust 3D/4D `parts`→`.glb`, projective `place`, 7-DoF/4D adjoint `fit`, \
lossless `.kpb` `bundle`, GRIC `trackCamera`, and sub-second neural `preview` (`auto` mode).
- `make`: run a media's generation steps (or poll/cancel `job`); fix `toMake.cannot` first.
- `render`: render draft/full video or export `.otio`/`.fcpxml` timeline `handoff`.

## Dual-layer authoring & on-demand manuals
- Use built-in tools for timeline editing, deterministic inspection/QC, Rust fitting/tracking, \
and proposals. When shell/Python is available for complex procedural 3D/4D scenes or loops, \
use `python/kerf` (`Scene3D`, `Project`, `World`) via `kerf run` and stage non-destructively \
with `Project.stage_proposal()` / `World.stage_proposal()` (`look(help=\"python\")`).
- Detailed field glossaries live on demand in `look(help=\"<topic>\")` (or `kerf://manual/<topic>`): \
`cuts`, `eye`, `scopes`, `shows`, `stands`, `track`, `mesh`, `sync`, `takes`, `proxy`, `direct`, \
`synth`, `edit`, `presets`, `steps`, `handoff`, `python`, `reference`.
- Load matching editorial playbooks on demand via `look(skill=\"<name>\")` (or `kerf://skill/<name>`).

## Editorial standards
Work like an editor. Inspect footage before choosing ranges, and verify proposals (preview, \
check findings, `proposal` frames/transcript/cuts) before finishing. Base every time, word, \
and frame on what you observed; never invent them. A `captions` line requires a prior \
`look(media=..., transcript=true)`. A refused script names the line and clip that stopped it.";

/// Fixed Turn-0 system prompt: compact guide, compact language reference, and
/// progressive-disclosure skill index (stable prefix for KV prompt caching).
pub fn system_prompt(skills: &[Skill]) -> String {
    kerf_skills::compose_system_prompt(
        &format!("{GUIDE}\n\n{}", reference_compact(Catalog::builtin())),
        skills,
    )
}

/// What a time is given as, said of each argument that takes one.
const TIME: &str = "Timecode (`01:00:04:12`), frames (`96f`), or seconds (`4.5s`).";
/// What a position of the sequence takes besides.
const ANCHORS: &str = "Or anchor (`c3.end-1f`, `c3.start`, marker id, `end`, `c3@<media tc>`).";
const PROPOSAL: &str = "Pending proposal id to inspect.";
const SEQUENCE: &str = "Sequence id (default: first sequence).";

pub(crate) fn metadata(name: &str) -> Option<(&'static str, Value, ToolAnnotations)> {
    Some(match name {
        "look" => (
            "Read project state, media, frames, G-buffers, numeric analyses, catalog, playbooks (`skill`), or topic manuals (`help`). No arguments returns the annotated document, proposals, `unplaced`, `toMake`, `cast`, `styles`, `brand`, and `models`.",
            input_schema::<LookInput>(),
            ToolAnnotations {
                read_only_hint: Some(true),
                destructive_hint: Some(false),
                idempotent_hint: Some(true),
            },
        ),
        "edit" => (
            "Run an edit script atomically as a reviewable proposal (returns diff, check findings, `snapped`, and before/after preview sheets; auto-accepted when user permissions allow). Supports `extend`/`revise`/`forward`, `restoreTake`, `carry`, `cast`, `scopes`, and `.kerfpreset` save/apply (`look(help=\"edit\")`).",
            input_schema::<EditInput>(),
            ToolAnnotations {
                read_only_hint: Some(false),
                destructive_hint: Some(false),
                idempotent_hint: Some(false),
            },
        ),
        "render" => (
            "Render a sequence (or `from`–`to` range, or `proposal`) to video as an async `job`, or export `.otio`/`.fcpxml` via `handoff` (`look(help=\"handoff\")`).",
            input_schema::<RenderInput>(),
            ToolAnnotations {
                read_only_hint: Some(false),
                destructive_hint: Some(false),
                idempotent_hint: Some(false),
            },
        ),
        "synth" => (
            "Zero-model 3D/4D `parts`→`.glb` compiler (`place`), 7-DoF/4D adjoint `fit`, lossless `.kpb` G-buffer `bundle`, GRIC `trackCamera`, and fast neural `preview` (`auto` mode). Full specs: `look(help=\"synth\")`.",
            input_schema::<SynthInput>(),
            ToolAnnotations {
                read_only_hint: Some(false),
                destructive_hint: Some(false),
                idempotent_hint: Some(false),
            },
        ),
        _ => return None,
    })
}

/// The input schema of a tool that reads its arguments into `T`, as an agent is shown it:
/// `T`'s schema, with each type in it written out in place, less what [`as_written`] leaves
/// out.
pub(crate) fn input_schema<T: JsonSchema>() -> Value {
    let mut schema = SchemaSettings::draft2020_12()
        .with(|settings| {
            settings.meta_schema = None;
            settings.inline_subschemas = true;
        })
        .with_transform(RecursiveTransform(as_written))
        .into_generator()
        .into_root_schema_for::<T>();
    // The type's name, which tells an agent nothing.
    schema.remove("title");
    schema.to_value()
}

/// Leave out of a schema what schemars adds and the input schemas do not say, which agents
/// have been shown and work by: a number's `format`, a field's `default` (where it matters,
/// the field's description says it), and the `null` schemars adds to an optional field's
/// type. The schemas say what a field is when it is given.
fn as_written(schema: &mut Schema) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    object.remove("format");
    object.remove("default");
    if let Some(Value::Array(types)) = object.get_mut("type") {
        types.retain(|name| name != "null");
        if let [only] = types.as_slice() {
            let only = only.clone();
            object.insert("type".to_owned(), only);
        }
    }
}

/// What `cuts` is said to take: `true`, `false`, or an object. What the object says is in the
/// field's description; the schema does not list it.
fn true_or_object(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": ["boolean", "object"]})
}

/// OpenAI-compatible array-of-objects schema for polymorphic JSON lists (`parts`, `bones`),
/// avoiding `schemars`'s boolean `"items": true` subschema for `Vec<serde_json::Value>`.
fn object_array(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "array", "items": {"type": "object"}})
}

// On a type that derives `JsonSchema`, a doc comment is what an agent is shown: on a field,
// its description in the input schema, and on the type, the description of a field of that
// type that has none of its own. What is said of these for the code alone is a plain comment.

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct LookInput {
    /// Load a full editorial playbook by exact name (or `""` to list all). Use alone.
    pub(super) skill: Option<String>,
    /// Load a detailed tool/workflow manual (`cuts`, `eye`, `scopes`, `shows`, `stands`, `track`, `mesh`, `sync`, `takes`, `proxy`, `direct`, `synth`, `edit`, `presets`, `steps`, `handoff`, `python`, `reference`; `""` lists topics). Use alone.
    pub(super) help: Option<String>,
    /// Inspect a `.kerfpreset` file (slots, `fits`, `made`). Use alone; see `help: "presets"`.
    pub(super) preset: Option<String>,
    /// List `.kerfpreset` files in the project. Use alone with `true`.
    #[serde(default)]
    pub(super) presets: bool,
    /// Inspect every parameter of one effect, transition, generator, or clip property id. Use alone.
    pub(super) effect: Option<String>,
    /// Search effects, transitions, generators, and clip properties by intent words (e.g. `"glow neon"`). Use alone or with `area`.
    pub(super) effects: Option<String>,
    /// Inspect a font family/face (`style`, `weight`, variable axes); `""` lists all families. Use alone.
    pub(super) font: Option<String>,
    /// With `effects`: filter by editor area.
    #[schemars(extend("enum" = kerf_model::Area::ALL.map(kerf_model::Area::name)))]
    pub(super) area: Option<String>,
    /// Media id to inspect (index, takes, source frames/sheet/transcript).
    pub(super) media: Option<String>,
    #[serde(default, deserialize_with = "one_or_many_strings")]
    #[schemars(
        length(min = 1, max = MAX_LOOK_FRAMES),
        description = format!("Frames to read: media positions with `media`, else sequence positions. {TIME} {ANCHORS}")
    )]
    pub(super) at: Vec<String>,
    /// Local speech transcript (up to 15 min/call) of `media` or sequence; reports `unheard` speech-like gaps.
    #[serde(default)]
    pub(super) transcript: bool,
    /// With `transcript`: include per-word timings for speech cuts.
    #[serde(default)]
    pub(super) words: bool,
    /// With `at`: numeric luma/RGB/zones/histogram/vectorscope/HDR scopes (`before` included with `proposal`). See `help: "scopes"`.
    #[serde(default)]
    pub(super) scopes: bool,
    /// With `media`: shot camera motion and LUFS loudness fact sheet.
    #[serde(default)]
    pub(super) facts: bool,
    /// Check title/caption readability contrast over `from`–`to`.
    #[serde(default)]
    pub(super) contrast: bool,
    /// Measure sequence EBU R128 loudness (LUFS, range, truePeak). Use with `sequence`/`proposal` only.
    #[serde(default)]
    pub(super) loudness: bool,
    /// Audio/speech cut audit (`true` or `{"pauses": <seconds>}` min 0.3): unclean cuts, `joins`, `pauses`, `repeats`, `restarts` (`cutTo`). See `help: "cuts"`.
    #[serde(default)]
    #[schemars(schema_with = "true_or_object")]
    pub(super) cuts: Option<Toggle<CutsWith>>,
    /// Eye-trace across video cuts between guided shots (`true` or `{"subjects": {"<media>": "<clip>"}}`). See `help: "eye"`.
    pub(super) eye: Option<Toggle<EyeWith>>,
    /// Zero-model visual tracker over `from`–`to`: point (`x`,`y`), planar (`corners`), roto (`inside`/`outside`/`box`), or 3D solve (`camera: true`). See `help: "track"`.
    pub(super) track: Option<TrackInput>,
    /// Multicam audio alignment for media ids (offsets, drift/jumps, `script`). See `help: "sync"`.
    #[serde(default)]
    pub(super) sync: Vec<String>,
    /// Contact sheet of N frames over `from`–`to` as one image (`media` or sequence, optional `pass`).
    #[schemars(range(min = 2, max = MAX_SHEET_FRAMES))]
    pub(super) sheet: Option<usize>,
    #[schemars(description = format!("Range start (`transcript`, `sheet`, `contrast`, `eye`, `track`, `cuts`, media onsets). {TIME} {ANCHORS}"))]
    pub(super) from: Option<String>,
    /// Range end.
    pub(super) to: Option<String>,
    /// Frame width in pixels (default 960; 320 per contact-sheet tile).
    #[schemars(range(min = 64, max = 1920))]
    pub(super) width: Option<u32>,
    /// With `at` or `sheet` on a sequence: G-buffer pass (`clay`, `depth`, `relative`, `normals`, `motion`, `ids`) instead of `picture`.
    #[schemars(extend("enum" = ["picture", "clay", "depth", "relative", "normals", "motion", "ids"]))]
    pub(super) pass: Option<String>,
    #[schemars(description = SEQUENCE)]
    pub(super) sequence: Option<String>,
    #[schemars(description = PROPOSAL)]
    pub(super) proposal: Option<String>,
    /// Inspect a project file or folder (`"."`, `"media"`) and return `media add` lines. Use alone.
    pub(super) file: Option<String>,
    /// With `at` on a sequence: GPU/CPU render attribution and per-frame ms cost.
    #[serde(default)]
    pub(super) cost: bool,
    /// With `at` on a sequence: per-clip screen-space `box`, visible share, occlusion (`hidden`/`by`), and `edges`. See `help: "shows"`.
    #[serde(default)]
    pub(super) shows: bool,
    /// 3D floor contact check (`floats`, `sunk`, `through`, grounding `script`). See `help: "stands"`.
    #[serde(default)]
    pub(super) stands: bool,
    /// Beat/onset keyframes for a `gen=signal@1` clip from an audio clip (`of`, `clip`, `hold`). Use alone.
    pub(super) signal: Option<SignalInput>,
    /// Inspect a `gen=mesh@1` glTF clip, extract embedded/external cameras, align sets (`beside`), or fit scale (`fits`). See `help: "mesh"`.
    pub(super) mesh: Option<MeshInput>,
    /// Compare a take's estimated depth media against the sequence guide's depth pass. See `help: "takes"`.
    pub(super) follows: Option<String>,
    /// Track one guide clip's subject in a generated take (`take`, `clip`). See `help: "takes"`.
    pub(super) placed: Option<PlacedInput>,
    /// Combined `follows` + `placed` take score (`take`, `depth`, `clips`). See `help: "takes"`.
    pub(super) held: Option<HeldInput>,
    /// Shot step DAG (`nodes`, `edges`, `takes`, `cannot`) for a generated media id. See `help: "takes"`.
    pub(super) graph: Option<String>,
    /// Score all kept takes of a generated media against its guide (`overlap`, `best`). See `help: "takes"`.
    pub(super) takes: Option<String>,
    /// Physics/camera/avoidance solver (`clip`+`target`+`at`, `follow`, `cameraPath`, or `separate`). See `help: "direct"`.
    pub(super) direct: Option<DirectInput>,
    /// 4D proxy-scene tools (`autoBlock`, `horizon`, `matte`, `coverage`, `lift`, `fit`/`fitTrack`, `refs`, `trustOut`). See `help: "proxy"`.
    pub(super) proxy: Option<ProxyInput>,
    /// Differentiable ASC CDL auto-grade solver (`clip`, `targetAt`/`targetMedia`) → `fx color.asccdl` script.
    #[serde(rename = "matchGrade")]
    pub(super) match_grade: Option<MatchGradeInput>,
}

/// What `cuts` or `eye` is given: `true`, or an object that says more of what is asked
/// (`With`). It takes whatever it is given, and keeps what is neither as `Wrong`, to be
/// refused where `look` reads it: a call is refused for the arguments `look` reads first
/// before it is refused for this one.
#[derive(Debug)]
pub(super) enum Toggle<T> {
    Off,
    On,
    With(T),
    Wrong,
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Toggle<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Value::deserialize(deserializer)? {
            Value::Bool(false) => Self::Off,
            Value::Bool(true) => Self::On,
            with @ Value::Object(_) => serde_json::from_value(with).map_or(Self::Wrong, Self::With),
            _ => Self::Wrong,
        })
    }
}

impl<T: JsonSchema> JsonSchema for Toggle<T> {
    fn schema_name() -> Cow<'static, str> {
        format!("Toggle_{}", T::schema_name()).into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = T::json_schema(generator);
        schema.insert("type".to_owned(), json!(["boolean", "object"]));
        schema
    }
}

// What `cuts` says as an object: from what length a pause is listed, in seconds.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CutsWith {
    #[serde(default, deserialize_with = "given")]
    pub(super) pauses: Option<f64>,
}

// What `eye` says as an object: the clip of its guide the eye is on in a shot, by the
// shot's media.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct EyeWith {
    #[serde(default, deserialize_with = "given")]
    pub(super) subjects: Option<BTreeMap<String, String>>,
}

/// A field that is a `T` where it is given: `null` is not one, where an `Option` read as it
/// comes would take it as the field not given.
fn given<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

// A take of a media, to go back to the steps it was made from.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RestoreInput {
    pub(super) media: String,
    #[schemars(range(min = 1))]
    pub(super) take: u32,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(super) struct HeldInput {
    // The media whose picture is the take.
    pub(super) take: String,
    // The media whose picture is the take's depth, as a model read it back.
    pub(super) depth: String,
    // The guide's clips that are its subjects, which the take is held to by their place.
    pub(super) clips: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(super) struct PlacedInput {
    // The media whose picture is the take.
    pub(super) take: String,
    // The clip of the guide whose subject is looked for.
    pub(super) clip: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(super) struct MeshInput {
    pub(super) clip: String,
    // A camera of the file, by its name or its number.
    pub(super) camera: Option<CameraName>,
    // A file that says where a camera the mesh's file does not hold was.
    pub(super) from: Option<String>,
    // Which frame of `from` the mesh was rebuilt from.
    pub(super) frame: Option<usize>,
    // How many frames of `from` a second has.
    #[schemars(extend("exclusiveMinimum" = 0))]
    pub(super) rate: Option<f64>,
    // How much of the mesh's file one of `from`'s units is.
    #[schemars(extend("exclusiveMinimum" = 0))]
    pub(super) scale: Option<f64>,
    // Another mesh clip whose file is in the same space, to be put in it with.
    pub(super) beside: Option<String>,
    // The media `from` is the camera of, to find `scale` from.
    pub(super) fits: Option<String>,
    // The lens the camera gets, degrees down the picture, in place of the one `from` has.
    #[schemars(extend("exclusiveMinimum" = 0, "exclusiveMaximum" = 180))]
    pub(super) lens: Option<f64>,
    // The camera clip its keys are written on.
    #[serde(rename = "as")]
    pub(super) onto: Option<String>,
}

/// A camera of a mesh's file, by its name or its number, as text: a number is read as the
/// text it is written as, and so is anything else given.
#[derive(Debug)]
pub(super) struct CameraName(pub(super) String);

impl<'de> Deserialize<'de> for CameraName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(match Value::deserialize(deserializer)? {
            Value::String(name) => name,
            other => other.to_string(),
        }))
    }
}

impl JsonSchema for CameraName {
    fn schema_name() -> Cow<'static, str> {
        "CameraName".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": ["string", "integer"]})
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct MatchGradeInput {
    pub(crate) clip: String,
    pub(crate) at: Option<String>,
    #[serde(rename = "targetAt")]
    pub(crate) target_at: Option<String>,
    #[serde(rename = "targetMedia")]
    pub(crate) target_media: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct DirectInput {
    pub(crate) clip: Option<String>,
    pub(crate) target: Option<[f64; 3]>,
    pub(crate) at: Option<String>,
    pub(crate) follow: Option<String>,
    #[serde(rename = "cameraPath")]
    #[schemars(extend("enum" = ["orbit", "crane", "whip"]))]
    pub(crate) camera_path: Option<String>,
    pub(crate) degrees: Option<f64>,
    pub(crate) rise: Option<f64>,
    #[serde(rename = "focusDepth")]
    pub(crate) focus_depth: Option<f64>,
    #[serde(default)]
    pub(crate) separate: Vec<String>,
    pub(crate) radius: Option<f64>,
    pub(crate) margin: Option<f64>,
    pub(crate) gamma: Option<f64>,
    pub(crate) camera: Option<String>,
    pub(crate) offset: Option<[f64; 3]>,
    pub(crate) smoothing: Option<f64>,
    pub(crate) fov: Option<f64>,
    #[schemars(range(min = 1))]
    pub(crate) every: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct LiftObsInput {
    pub(crate) frame: i64,
    pub(crate) u: f64,
    pub(crate) v: f64,
    #[serde(rename = "heightShare")]
    pub(crate) height_share: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct LiftInput {
    pub(crate) clip: String,
    pub(crate) points: Vec<LiftObsInput>,
    #[serde(rename = "groundY")]
    pub(crate) ground_y: Option<f64>,
    pub(crate) smooth: Option<f64>,
    pub(crate) height: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct AutoBlockInput {
    #[schemars(extend("enum" = ["car", "human", "box", "room"]))]
    pub(crate) kind: Option<String>,
    pub(crate) clip: Option<String>,
    #[serde(default)]
    #[schemars(with = "Vec<Vec<f64>>")]
    pub(crate) inside: Vec<[f64; 2]>,
    #[serde(default)]
    #[schemars(with = "Vec<Vec<f64>>")]
    pub(crate) outside: Vec<[f64; 2]>,
    #[serde(rename = "box")]
    #[schemars(with = "Option<Vec<f64>>")]
    pub(crate) bbox: Option<[f64; 4]>,
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
    #[serde(rename = "groundY")]
    pub(crate) ground_y: Option<f64>,
    pub(crate) smooth: Option<f64>,
    #[schemars(range(min = 2, max = 6))]
    pub(crate) knots: Option<usize>,
    pub(crate) refine: Option<bool>,
    #[serde(rename = "addRoom")]
    #[serde(default)]
    pub(crate) add_room: bool,
    #[serde(rename = "matteOut")]
    pub(crate) matte_out: Option<String>,
    #[serde(rename = "trustOut")]
    pub(crate) trust_out: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct ProxyInput {
    pub(crate) matte: Option<String>,
    #[serde(default)]
    pub(crate) clips: Vec<String>,
    #[serde(default)]
    pub(crate) coverage: bool,
    #[serde(default)]
    pub(crate) horizon: bool,
    pub(crate) at: Option<String>,
    #[serde(rename = "focusDepth")]
    pub(crate) focus_depth: Option<f64>,
    pub(crate) fit: Option<String>,
    #[serde(rename = "fitTrack")]
    pub(crate) fit_track: Option<String>,
    #[schemars(range(min = 2, max = 6))]
    pub(crate) knots: Option<usize>,
    pub(crate) lift: Option<LiftInput>,
    #[serde(rename = "autoBlock")]
    pub(crate) auto_block: Option<AutoBlockInput>,
    #[schemars(range(min = 1, max = 24))]
    pub(crate) frames: Option<usize>,
    #[schemars(range(min = 1, max = 16))]
    pub(crate) refs: Option<usize>,
    pub(crate) media: Option<String>,
    #[serde(rename = "trustOut")]
    pub(crate) trust_out: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(super) struct SignalInput {
    pub(super) of: String,
    pub(super) clip: String,
    #[schemars(range(min = 1))]
    pub(super) hold: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(super) struct TrackInput {
    pub(super) x: Option<f64>,
    pub(super) y: Option<f64>,
    // The schemas of these four say lists of numbers; the reading takes four pairs
    // (`corners`), pairs (`inside`, `outside`), and four (`box`).
    #[schemars(with = "Option<Vec<Vec<f64>>>")]
    pub(super) corners: Option<[[f64; 2]; 4]>,
    #[serde(default)]
    #[schemars(with = "Vec<Vec<f64>>")]
    pub(super) inside: Vec<[f64; 2]>,
    #[serde(default)]
    #[schemars(with = "Vec<Vec<f64>>")]
    pub(super) outside: Vec<[f64; 2]>,
    #[serde(rename = "box")]
    #[schemars(with = "Option<Vec<f64>>")]
    pub(super) bbox: Option<[f64; 4]>,
    #[serde(default)]
    pub(super) camera: bool,
    pub(super) fov: Option<f64>,
    pub(super) clip: Option<String>,
}

/// What the schemas of `look`'s `track`, `mesh`, `held`, `placed` and `signal` say
/// of fields they do not have: nothing, though each of them refuses one.
fn fields_unsaid(schema: &mut Schema) {
    schema.remove("additionalProperties");
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("anyOf" = [{"required": ["script"]}, {"required": ["restoreTake"]}, {"required": ["carry"]}, {"required": ["cast"]}, {"required": ["preset"]}, {"required": ["savePreset"]}, {"required": ["forward"]}]))]
pub(super) struct EditInput {
    /// Edit script (one operation per line, atomic).
    #[schemars(length(min = 1))]
    pub(super) script: Option<String>,
    /// Save accepted sequence to a new `.kerfpreset` file (never overwrites).
    #[serde(rename = "savePreset")]
    pub(super) save_preset: Option<String>,
    /// Display name for `savePreset`.
    pub(super) name: Option<String>,
    /// `.kerfpreset` file to apply (inspect with `look(preset=...)` first; see `help: "presets"`).
    pub(super) preset: Option<String>,
    /// Sequence id to save or replace with a preset (default: first).
    pub(super) sequence: Option<String>,
    /// Slot bindings `{slot: {media, from}}` for `preset`.
    #[serde(default)]
    pub(super) bindings: BTreeMap<String, crate::presets::BindingInput>,
    /// Replacement text per template clip id for `preset`.
    #[serde(default)]
    pub(super) texts: BTreeMap<String, String>,
    /// Pending proposal id (newest version) to append lines onto.
    pub(super) extend: Option<String>,
    /// Pending proposal id to replace from the base project.
    pub(super) revise: Option<String>,
    /// Stale pending proposal id (alone) to rebase onto the current revision.
    pub(super) forward: Option<String>,
    /// Restore a media's steps from a previous kept take (`{media, take}`). Use alone.
    #[serde(rename = "restoreTake")]
    pub(super) restore_take: Option<RestoreInput>,
    /// Media ids with legacy `recipe=` files to inline as document steps.
    #[serde(default, deserialize_with = "one_or_many_strings")]
    #[schemars(length(min = 1))]
    pub(super) carry: Vec<String>,
    /// New `cast`/`style` lines to append to the project cast file immediately.
    #[serde(default, deserialize_with = "one_or_many_strings")]
    pub(super) cast: Vec<String>,
    /// Sequence positions to read post-edit + `before` color scopes in the same call.
    #[serde(default, deserialize_with = "one_or_many_strings")]
    #[schemars(length(max = MAX_LOOK_FRAMES))]
    pub(super) scopes: Vec<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RenderInput {
    /// `draft` (360p 15fps, default) or `full` (sequence resolution/rate).
    #[schemars(extend("enum" = ["draft", "full"]))]
    pub(super) quality: Option<String>,
    #[schemars(description = format!("Range start. {TIME} {ANCHORS}"))]
    pub(super) from: Option<String>,
    /// Range end.
    pub(super) to: Option<String>,
    #[schemars(description = SEQUENCE)]
    pub(super) sequence: Option<String>,
    #[schemars(description = PROPOSAL)]
    pub(super) proposal: Option<String>,
    /// Render job id to poll or cancel.
    pub(super) job: Option<String>,
    /// With `job`: cancel the render.
    #[serde(default)]
    pub(super) cancel: bool,
    /// Export timeline file (`otio` or `fcpxml`) to `deliveries/` instead of rendering; report `notCarried`.
    #[schemars(extend("enum" = kerf_interchange::Format::ALL.map(kerf_interchange::Format::name)))]
    pub(super) handoff: Option<String>,
}

// Projective placement from 2D bbox `[x0, y0, x1, y1]` (0..=1) on groundY.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct SynthPlaceInput {
    #[serde(rename = "box")]
    #[schemars(with = "Vec<f64>")]
    pub(crate) bbox: [f64; 4],
    #[serde(rename = "groundY")]
    pub(crate) ground_y: Option<f64>,
    #[serde(rename = "rotateY")]
    pub(crate) rotate_y: Option<f64>,
}

// Reynolds-Transport 7-DoF rigid or 4D Euler-Lagrange trajectory adjoint fit.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct SynthFitInput {
    pub(crate) clip: String,
    pub(crate) matte: Option<String>,
    #[serde(rename = "box")]
    #[schemars(with = "Option<Vec<f64>>")]
    pub(crate) bbox: Option<[f64; 4]>,
    #[serde(default)]
    #[schemars(with = "Vec<Vec<f64>>")]
    pub(crate) inside: Vec<[f64; 2]>,
    #[serde(default)]
    #[schemars(with = "Vec<Vec<f64>>")]
    pub(crate) outside: Vec<[f64; 2]>,
    pub(crate) at: Option<String>,
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
    #[schemars(range(min = 1, max = 16))]
    pub(crate) keyframes: Option<usize>,
    #[serde(rename = "allowTiltRoll")]
    pub(crate) allow_tilt_roll: Option<bool>,
    #[schemars(range(min = 5, max = 160))]
    pub(crate) iterations: Option<usize>,
}

// Single-batch multi-pass lossless `.kpb` G-buffer bundle export.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct SynthBundleInput {
    pub(crate) out: String,
    #[serde(default)]
    pub(crate) passes: Vec<String>,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) fps: Option<u32>,
    pub(crate) frames: Option<usize>,
    pub(crate) at: Option<String>,
    #[serde(rename = "includeBg")]
    pub(crate) include_bg: Option<bool>,
    #[serde(rename = "cleanPlate")]
    pub(crate) clean_plate: Option<bool>,
}

// Zero-model GRIC SO(3)/SE(3) camera tracking -> `gen=camera@1` keyframes.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct SynthTrackCameraInput {
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
    #[serde(rename = "maxFrames")]
    #[schemars(range(min = 3, max = 240))]
    pub(crate) max_frames: Option<usize>,
    pub(crate) fov: Option<f64>,
    #[serde(rename = "excludeBox")]
    pub(crate) exclude_box: Option<[f64; 4]>,
    pub(crate) track: Option<String>,
    pub(crate) clip: Option<String>,
    #[serde(rename = "workWidth")]
    #[schemars(range(min = 160, max = 640))]
    pub(crate) work_width: Option<u32>,
    #[serde(rename = "backgroundOnly")]
    pub(crate) background_only: Option<bool>,
    #[serde(rename = "splitCuts")]
    pub(crate) split_cuts: Option<bool>,
}

// Synchronous low-latency neural preview (`POST /v1/preview`, requires `auto` permissions).
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = fields_unsaid)]
pub(crate) struct SynthPreviewInput {
    pub(crate) prompt: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) still: Option<bool>,
    pub(crate) at: Option<String>,
    pub(crate) seconds: Option<f64>,
    #[schemars(extend("enum" = ["vae", "surrogate"]))]
    pub(crate) decode: Option<String>,
    #[serde(rename = "bgPreserve")]
    pub(crate) bg_preserve: Option<bool>,
    #[serde(rename = "cleanPlate")]
    pub(crate) clean_plate: Option<bool>,
    pub(crate) first: Option<String>,
    #[serde(default, deserialize_with = "one_or_many_strings")]
    pub(crate) refs: Vec<String>,
    pub(crate) seed: Option<u64>,
    #[serde(rename = "editLambda")]
    pub(crate) edit_lambda: Option<f64>,
    #[serde(rename = "regionLambdas")]
    pub(crate) region_lambdas: Option<String>,
    #[serde(rename = "checkpointSteps")]
    pub(crate) checkpoint_steps: Option<String>,
    #[serde(rename = "forkBranch")]
    pub(crate) fork_branch: Option<String>,
    #[serde(rename = "reentryStep")]
    pub(crate) reentry_step: Option<u32>,
    #[serde(rename = "codeOnly")]
    pub(crate) code_only: Option<bool>,
    #[serde(rename = "memoryBank")]
    pub(crate) memory_bank: Option<String>,
    #[serde(rename = "memoryWrite")]
    pub(crate) memory_write: Option<bool>,
    #[serde(rename = "memoryStrength")]
    pub(crate) memory_strength: Option<f64>,
    pub(crate) out: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SynthInput {
    /// Output `.glb` path (default `"assets/synth.glb"`).
    pub(crate) out: Option<String>,
    /// Declarative 3D parts (`box`, `sphere`, `cylinder`, `capsule`, `torus`, `extrude`, `lathe`, `loft`, `heightfield`, `sdf`, `mesh`, `humanoid`, `skeleton`) compiled to `.glb` + `edit` script (`look(help="synth")`).
    #[serde(default)]
    #[schemars(schema_with = "object_array")]
    pub(crate) parts: Vec<Value>,
    /// Shift lowest vertex to `y = 0` (default `true`).
    #[serde(rename = "groundBase")]
    pub(crate) ground_base: Option<bool>,
    /// Center assembly X/Z around 0 (default `false`).
    #[serde(rename = "centerXz")]
    pub(crate) center_xz: Option<bool>,
    /// Clip id in emitted `edit` script (default `"s3d1"`).
    pub(crate) clip: Option<String>,
    /// Track id in emitted `edit` script (default `"V_3d"`).
    pub(crate) track: Option<String>,
    /// Clip `height` in frame heights (default `0.55`).
    pub(crate) height: Option<f64>,
    /// Clip start position (default `"0f"`).
    pub(crate) at: Option<String>,
    /// Clip duration (default `"5s"`).
    pub(crate) dur: Option<String>,
    /// Projective 2D `box` placement onto `groundY`.
    pub(crate) place: Option<SynthPlaceInput>,
    /// 7-DoF rigid or 4D trajectory adjoint fit (`clip` against `matte` or raw-video `box`).
    pub(crate) fit: Option<SynthFitInput>,
    /// Single-batch lossless `.kpb` G-buffer bundle (`out`, `passes`, `includeBg`, `cleanPlate`).
    pub(crate) bundle: Option<SynthBundleInput>,
    /// Zero-model GRIC SO(3)/SE(3) moving-camera tracker → `gen=camera@1` keyframes.
    #[serde(rename = "trackCamera")]
    pub(crate) track_camera: Option<SynthTrackCameraInput>,
    /// Fast neural lookdev preview (`POST /v1/preview`, `still` or clip, `auto` permissions).
    pub(crate) preview: Option<SynthPreviewInput>,
    #[schemars(description = SEQUENCE)]
    pub(crate) sequence: Option<String>,
    #[schemars(description = PROPOSAL)]
    pub(crate) proposal: Option<String>,
}

/// A list of strings, or a single string taken as a one-element list, or null as empty.
fn one_or_many_strings<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::Null => Ok(Vec::new()),
        Value::String(one) => Ok(vec![one]),
        other => Vec::<String>::deserialize(other).map_err(serde::de::Error::custom),
    }
}

/// Remove top-level `null` entries from a tool argument object so models that
/// explicitly pass `null` for unused optional fields (including `bool`, `Vec`,
/// and `BTreeMap` defaults) do not trigger spurious `INVALID_ARGUMENTS` errors.
pub(crate) fn strip_top_level_nulls(arguments: Value) -> Value {
    match arguments {
        Value::Null => json!({}),
        Value::Object(mut fields) => {
            fields.retain(|_, value| !value.is_null());
            Value::Object(fields)
        }
        other => other,
    }
}

pub(crate) fn input<T: DeserializeOwned>(arguments: Value) -> Result<T, McpError> {
    serde_json::from_value(strip_top_level_nulls(arguments))
        .map_err(|error| McpError::new(McpCode::InvalidArguments, error.to_string()))
}
