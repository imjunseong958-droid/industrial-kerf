//! Looks: the playful effects of a short-form editor written in the Kerf
//! language, combining built-in effects, keyframes, and masks behind a few
//! parameters.
//!
//! A look is read from a `.kerflook` file ([`read`]), listed in the catalog
//! as an effect or a transition of its own ([`Catalog::define_look`]), and
//! expanded into built-ins before anything draws ([`expand`]), so documents
//! keep the one line that names it. Expressions are `$param`, numbers,
//! times (`12f`, `0.5s`), percentages of a transition (`30%`), the number a
//! choice picks (`$direction[1,-1,0,0]`, one for each option), `+ - * /`,
//! and parentheses, so a look always expands the same way and is safe to
//! open from anyone. Keys land on frames, each holding what the look's curve
//! is at its frame.

use crate::catalog::{Catalog, Domain, Engine, FxDef, FxKind, ParamDef, ParamType};
use crate::model::{Clip, Content, Effect, Marker, Mask, MaskMode, MaskShape, Params, Project};
use crate::{Id, Interp, Keyframe, Param, Rate, Rgba, Time, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Most bytes in a look file.
pub const MAX_BYTES: usize = 256 << 10;
/// Most parameters and effects a look has.
pub const MAX_PARAMS: usize = 32;
pub const MAX_EFFECTS: usize = 16;
/// Most keyframes an animated property expands to.
pub const MAX_KEYS: usize = 256;

/// How a look's value for a property goes with the clip's own.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mix {
    Add,
    Multiply,
    /// A switch, which the look's value stands for: a clip a turn puts in depth is in depth.
    Switch,
    /// A color, which the look's value stands for.
    Color,
}

/// The properties a look sets, and how it goes with the clip's own value.
const PROPS: &[(&str, Mix)] = &[
    ("x", Mix::Add),
    ("y", Mix::Add),
    ("rotation", Mix::Add),
    ("scale", Mix::Multiply),
    ("scale_x", Mix::Multiply),
    ("scale_y", Mix::Multiply),
    ("opacity", Mix::Multiply),
    ("shutter", Mix::Add),
    ("three_d", Mix::Switch),
    ("z", Mix::Add),
    ("rotate_x", Mix::Add),
    ("rotate_y", Mix::Add),
    ("border", Mix::Add),
    ("border_color", Mix::Color),
];

/// What a look applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum On {
    /// A picture clip.
    Clip,
    /// A title generator.
    Title,
    /// The cut between two clips.
    Transition,
}

impl On {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Clip => "clip",
            Self::Title => "title",
            Self::Transition => "transition",
        }
    }
}

/// Which clip a line changes: the look's own, or, for a transition, the
/// clip it leaves (`a`) or enters (`b`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Clip,
    A,
    B,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub id: Id,
    pub version: u32,
    pub name: String,
    pub category: String,
    pub on: On,
    pub doc: String,
    /// Parameters, with their defaults as written (times in frames
    /// count at the sequence's rate when the look expands).
    pub params: Vec<LookParam>,
    pub lines: Vec<Line>,
    /// Where it was read from: a file, or `bundled`.
    pub source: String,
    /// The file as written, which a preset carries.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LookParam {
    pub def: ParamDef,
    /// The default as written, for a number or time.
    pub default: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Line {
    /// A property of the clip, combined with the clip's own.
    Set {
        side: Side,
        prop: String,
        value: Val,
        line: usize,
    },
    /// A built-in effect, run where the look sits in the clip's stack.
    Fx {
        side: Side,
        fx: Id,
        version: u32,
        params: Vec<(String, Val)>,
        line: usize,
    },
    /// A mask for the look's effects to read; its name is the look's own.
    Mask {
        side: Side,
        name: Id,
        shape: MaskShape,
        mode: MaskMode,
        inverted: bool,
        params: Vec<(String, Val)>,
        line: usize,
    },
}

/// A value a look writes.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Expr(Expr),
    Keys(Vec<Key>),
    /// A choice, switch, color, or text, as a document writes it, or a
    /// parameter of the same kind (`$tint`).
    Word(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Key {
    pub at: Expr,
    pub value: Expr,
    pub interp: Interp,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Number(f64),
    Frames(f64),
    Seconds(f64),
    /// A share of a transition, from 0 to 1.
    Percent(f64),
    Param(String),
    /// The number a choice parameter picks, one for each of its options in order:
    /// `$direction[1,-1,0,0]`.
    Pick(String, Vec<f64>),
    Neg(Box<Expr>),
    Op(char, Box<Expr>, Box<Expr>),
}

/// What an expression gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Number,
    /// Seconds.
    Time,
    /// A share of a transition.
    Percent,
}

impl Kind {
    const fn name(self) -> &'static str {
        match self {
            Self::Number => "a number",
            Self::Time => "a time",
            Self::Percent => "a percentage",
        }
    }
}

/// A look's line went wrong: where, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookError {
    pub source: String,
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl std::fmt::Display for LookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}:{}: {}",
            self.source, self.line, self.column, self.message
        )
    }
}

impl std::error::Error for LookError {}

// ---------------------------------------------------------------- reading

/// One argument of a line: `key=value` or a bare word, where it starts.
struct Arg {
    key: Option<String>,
    value: String,
    quoted: bool,
    column: usize,
}

/// Read a look file. Its effects and parameters are checked against a
/// catalog when it is defined in one.
pub fn read(text: &str, source: &str) -> Result<Look, LookError> {
    let fail = |line: usize, column: usize, message: String| LookError {
        source: source.to_owned(),
        line,
        column,
        message,
    };
    if text.len() > MAX_BYTES {
        return Err(fail(
            1,
            1,
            format!("a look is at most {} KiB", MAX_BYTES >> 10),
        ));
    }
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(n, l)| (n + 1, l))
        .filter(|(_, l)| !l.trim().is_empty() && !l.trim_start().starts_with('#'));
    match lines.next() {
        Some((_, first)) if first.trim() == "kerf-look 1" => {}
        Some((n, _)) => return Err(fail(n, 1, "a look starts with `kerf-look 1`".into())),
        None => return Err(fail(1, 1, "a look starts with `kerf-look 1`".into())),
    }
    let (n, header) = lines
        .next()
        .ok_or_else(|| fail(1, 1, "missing the `look` line".into()))?;
    let args = split(header).map_err(|(column, message)| fail(n, column, message))?;
    if args.first().map(|a| a.value.as_str()) != Some("look")
        || args.first().is_some_and(|a| a.key.is_some())
    {
        return Err(fail(n, 1, "expected `look <id> version=… on=…`".into()));
    }
    let id_arg = args
        .get(1)
        .filter(|a| a.key.is_none())
        .ok_or_else(|| fail(n, 1, "the look needs an id, as in `look look.shake`".into()))?;
    let id = Id::new(id_arg.value.as_str()).map_err(|e| fail(n, id_arg.column, e.to_string()))?;
    if !id.as_str().starts_with("look.") {
        return Err(fail(
            n,
            id_arg.column,
            format!("a look's id starts with `look.`, not `{id}`"),
        ));
    }
    let field = |key: &str| args.iter().find(|a| a.key.as_deref() == Some(key));
    let version = match field("version") {
        Some(arg) => arg
            .value
            .parse::<u32>()
            .ok()
            .filter(|v| *v > 0)
            .ok_or_else(|| fail(n, arg.column, "`version` is a whole number from 1".into()))?,
        None => return Err(fail(n, 1, "the look needs `version=`".into())),
    };
    let on = match field("on").map(|a| (a.value.as_str(), a.column)) {
        Some(("clip", _)) => On::Clip,
        Some(("title", _)) => On::Title,
        Some(("transition", _)) => On::Transition,
        Some((other, column)) => {
            return Err(fail(
                n,
                column,
                format!("`on` is clip, title, or transition, not `{other}`"),
            ));
        }
        None => {
            return Err(fail(
                n,
                1,
                "the look needs `on=` (clip, title, or transition)".into(),
            ))
        }
    };
    for arg in &args[2..] {
        match arg.key.as_deref() {
            Some("version" | "on" | "name" | "category") => {}
            _ => {
                return Err(fail(
                    n,
                    arg.column,
                    format!(
                        "unknown look field `{}`",
                        arg.key.as_deref().unwrap_or(&arg.value)
                    ),
                ))
            }
        }
    }
    let mut look = Look {
        name: field("name").map_or_else(
            || id.as_str().trim_start_matches("look.").to_owned(),
            |a| a.value.clone(),
        ),
        category: field("category").map_or_else(|| "Looks".to_owned(), |a| a.value.clone()),
        id,
        version,
        on,
        doc: String::new(),
        params: Vec::new(),
        lines: Vec::new(),
        source: source.to_owned(),
        text: text.to_owned(),
    };
    for (n, text) in lines {
        let args = split(text).map_err(|(column, message)| fail(n, column, message))?;
        let mut args = args.into_iter().peekable();
        let first = args
            .next()
            .expect("blank lines were dropped above, and `split` makes every word an argument");
        let (side, word) = match first.value.as_str() {
            "a" | "b" if first.key.is_none() && on == On::Transition => {
                let side = if first.value == "a" { Side::A } else { Side::B };
                let next = args.next().ok_or_else(|| {
                    fail(
                        n,
                        first.column,
                        "`a` and `b` come before set, fx, or mask".into(),
                    )
                })?;
                (side, next)
            }
            "a" | "b" if first.key.is_none() => {
                return Err(fail(
                    n,
                    first.column,
                    "`a` and `b` are for transition looks".into(),
                ));
            }
            _ => (
                if on == On::Transition {
                    Side::A
                } else {
                    Side::Clip
                },
                first,
            ),
        };
        let rest: Vec<Arg> = args.collect();
        let at = |arg: &Arg| arg.column;
        match word.value.as_str() {
            "doc" => {
                let text = rest
                    .first()
                    .filter(|a| a.quoted && a.key.is_none() && rest.len() == 1)
                    .ok_or_else(|| fail(n, word.column, "`doc` takes one quoted text".into()))?;
                look.doc = text.value.clone();
            }
            "param" => {
                if look.params.len() == MAX_PARAMS {
                    return Err(fail(
                        n,
                        word.column,
                        format!("a look has at most {MAX_PARAMS} parameters"),
                    ));
                }
                let param = param(&rest)
                    .map_err(|(column, message)| fail(n, column.unwrap_or(word.column), message))?;
                if look.params.iter().any(|p| p.def.name == param.def.name) {
                    return Err(fail(
                        n,
                        word.column,
                        format!("parameter `{}` is declared twice", param.def.name),
                    ));
                }
                look.params.push(param);
            }
            "set" => {
                let [arg] = rest.as_slice() else {
                    return Err(fail(
                        n,
                        word.column,
                        "`set` takes one property=value".into(),
                    ));
                };
                let prop = arg
                    .key
                    .clone()
                    .ok_or_else(|| fail(n, at(arg), "`set` takes property=value".into()))?;
                if !PROPS.iter().any(|(name, _)| *name == prop) {
                    return Err(fail(
                        n,
                        at(arg),
                        format!(
                            "a look cannot set `{prop}`; it sets {}",
                            PROPS.iter().map(|(p, _)| *p).collect::<Vec<_>>().join(", ")
                        ),
                    ));
                }
                let value = val(arg).map_err(|message| fail(n, at(arg), message))?;
                let how = PROPS
                    .iter()
                    .find(|(p, _)| *p == prop)
                    .map_or(Mix::Add, |(_, how)| *how);
                let wrong = match (&value, how) {
                    (Val::Word(word), _) if word.starts_with('$') => None,
                    (Val::Word(word), Mix::Switch) if word == "true" || word == "false" => None,
                    (Val::Word(word), Mix::Color) if Rgba::parse(word).is_some() => None,
                    (Val::Expr(_) | Val::Keys(_), Mix::Add | Mix::Multiply) => None,
                    (_, Mix::Switch) => Some(format!("`{prop}` is true or false")),
                    (_, Mix::Color) => Some(format!("`{prop}` is a color, like #ffffff")),
                    (Val::Word(word), _) => Some(format!("`{prop}` is a number, not `{word}`")),
                };
                if let Some(wrong) = wrong {
                    return Err(fail(n, at(arg), wrong));
                }
                look.lines.push(Line::Set {
                    side,
                    prop,
                    value,
                    line: n,
                });
            }
            "fx" => {
                if look
                    .lines
                    .iter()
                    .filter(|l| matches!(l, Line::Fx { .. }))
                    .count()
                    == MAX_EFFECTS
                {
                    return Err(fail(
                        n,
                        word.column,
                        format!("a look has at most {MAX_EFFECTS} effects"),
                    ));
                }
                let (reference, params) = rest
                    .split_first()
                    .filter(|(r, _)| r.key.is_none())
                    .ok_or_else(|| {
                        fail(
                            n,
                            word.column,
                            "`fx` names an effect, as in `fx blur.gaussian@1`".into(),
                        )
                    })?;
                let (fx, version) = reference.value.split_once('@').ok_or_else(|| {
                    fail(
                        n,
                        at(reference),
                        format!(
                            "`{}` needs its version, as in `{}@1`",
                            reference.value, reference.value
                        ),
                    )
                })?;
                let fx = Id::new(fx).map_err(|e| fail(n, at(reference), e.to_string()))?;
                if fx.as_str().starts_with("look.") {
                    return Err(fail(
                        n,
                        at(reference),
                        "looks do not contain other looks".into(),
                    ));
                }
                let version = version
                    .parse::<u32>()
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or_else(|| {
                        fail(
                            n,
                            at(reference),
                            "a version is a whole number from 1".into(),
                        )
                    })?;
                let params = params
                    .iter()
                    .map(|arg| {
                        let key = arg.key.clone().ok_or_else(|| {
                            fail(n, at(arg), "effect parameters are name=value".into())
                        })?;
                        Ok((key, val(arg).map_err(|message| fail(n, at(arg), message))?))
                    })
                    .collect::<Result<_, LookError>>()?;
                look.lines.push(Line::Fx {
                    side,
                    fx,
                    version,
                    params,
                    line: n,
                });
            }
            "mask" => {
                let (name, rest) = rest
                    .split_first()
                    .filter(|(r, _)| r.key.is_none())
                    .ok_or_else(|| {
                        fail(
                            n,
                            word.column,
                            "`mask` names its mask, as in `mask ring ellipse=…`".into(),
                        )
                    })?;
                let name =
                    Id::new(name.value.as_str()).map_err(|e| fail(n, at(name), e.to_string()))?;
                let mut shape = None;
                let mut mode = MaskMode::None;
                let mut inverted = false;
                let mut params = Vec::new();
                for arg in rest {
                    let numbers = || -> Result<Vec<f64>, LookError> {
                        arg.value
                            .split(',')
                            .map(|v| v.trim().parse::<f64>().ok().filter(|v| v.is_finite()))
                            .collect::<Option<Vec<_>>>()
                            .ok_or_else(|| {
                                fail(
                                    n,
                                    at(arg),
                                    "an outline is numbers across the picture".into(),
                                )
                            })
                    };
                    match arg.key.as_deref() {
                        Some("rect") | Some("ellipse") => {
                            let v = numbers()?;
                            let [a, b, c, d] = v[..] else {
                                return Err(fail(
                                    n,
                                    at(arg),
                                    "rect= and ellipse= take four numbers".into(),
                                ));
                            };
                            shape = Some(if arg.key.as_deref() == Some("rect") {
                                MaskShape::Rect([a, b, c, d])
                            } else {
                                MaskShape::Ellipse([a, b, c, d])
                            });
                        }
                        Some("points") => {
                            let v: Vec<f64> = arg
                                .value
                                .split_whitespace()
                                .flat_map(|p| p.split(','))
                                .map(|v| v.parse::<f64>().ok())
                                .collect::<Option<_>>()
                                .ok_or_else(|| fail(n, at(arg), "points= is x,y pairs".into()))?;
                            if v.len() < 4 || v.len() % 2 == 1 {
                                return Err(fail(
                                    n,
                                    at(arg),
                                    "points= is two or more x,y pairs".into(),
                                ));
                            }
                            shape = Some(MaskShape::Polygon {
                                points: v.chunks(2).map(|p| [p[0], p[1]]).collect(),
                                closed: true,
                                soft: Vec::new(),
                            });
                        }
                        Some("mode") => {
                            mode = MaskMode::parse(&arg.value).ok_or_else(|| {
                                fail(n, at(arg), format!("unknown mask mode `{}`", arg.value))
                            })?;
                        }
                        Some("inverted") => inverted = arg.value == "true",
                        Some(key) => params.push((
                            key.to_owned(),
                            val(arg).map_err(|message| fail(n, at(arg), message))?,
                        )),
                        None => {
                            return Err(fail(
                                n,
                                at(arg),
                                format!("unknown mask field `{}`", arg.value),
                            ))
                        }
                    }
                }
                let shape = shape.ok_or_else(|| {
                    fail(
                        n,
                        word.column,
                        "a mask needs rect=, ellipse=, or points=".into(),
                    )
                })?;
                if look.lines.iter().any(|l| matches!(l, Line::Mask { name: other, side: s, .. } if *other == name && *s == side)) {
                    return Err(fail(n, word.column, format!("two masks named `{name}`")));
                }
                look.lines.push(Line::Mask {
                    side,
                    name,
                    shape,
                    mode,
                    inverted,
                    params,
                    line: n,
                });
            }
            other => {
                return Err(fail(
                    n,
                    word.column,
                    format!("unknown look line `{other}`; use doc, param, set, fx, or mask"),
                ));
            }
        }
    }
    if look.doc.is_empty() {
        return Err(fail(
            1,
            1,
            "a look says what it does with `doc \"…\"`".into(),
        ));
    }
    look.check_expressions()?;
    Ok(look)
}

/// Split a line into arguments: words, `key=value`, quoted text, and
/// `{…}` groups, each kept whole.
fn split(line: &str) -> Result<Vec<Arg>, (usize, String)> {
    let mut args = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let column = i + 1;
        let mut key = None;
        let mut value = String::new();
        let mut quoted = false;
        while i < chars.len() && !chars[i].is_whitespace() {
            match chars[i] {
                '=' if key.is_none() && !quoted => {
                    key = Some(std::mem::take(&mut value));
                    i += 1;
                }
                '"' => {
                    i += 1;
                    while i < chars.len() && chars[i] != '"' {
                        if chars[i] == '\\' && i + 1 < chars.len() {
                            i += 1;
                        }
                        value.push(chars[i]);
                        i += 1;
                    }
                    if i == chars.len() {
                        return Err((column, "unclosed quote".into()));
                    }
                    quoted = true;
                    i += 1;
                }
                '{' => {
                    let start = i;
                    while i < chars.len() && chars[i] != '}' {
                        i += 1;
                    }
                    if i == chars.len() {
                        return Err((column, "unclosed `{`".into()));
                    }
                    value.extend(&chars[start..=i]);
                    i += 1;
                }
                c => {
                    value.push(c);
                    i += 1;
                }
            }
        }
        args.push(Arg {
            key,
            value,
            quoted,
            column,
        });
    }
    Ok(args)
}

/// Why a `param` line does not read, with the column it points at, if any.
type ParamError = (Option<usize>, String);

/// A `param` line's parameter.
fn param(args: &[Arg]) -> Result<LookParam, ParamError> {
    let (name, ty, rest) = match args {
        [name, ty, rest @ ..] if name.key.is_none() && ty.key.is_none() => (name, ty, rest),
        _ => {
            return Err((
                None,
                "a parameter is `param <name> <type> default=…`".into(),
            ))
        }
    };
    let field = |key: &str| rest.iter().find(|a| a.key.as_deref() == Some(key));
    for arg in rest {
        if !matches!(
            arg.key.as_deref(),
            Some("default" | "range" | "options" | "doc")
        ) {
            return Err((
                Some(arg.column),
                format!(
                    "unknown parameter field `{}`",
                    arg.key.as_deref().unwrap_or(&arg.value)
                ),
            ));
        }
    }
    if Id::new(name.value.as_str()).is_err() || name.value.contains('.') {
        return Err((
            Some(name.column),
            format!("`{}` is not a parameter name", name.value),
        ));
    }
    let default = field("default");
    let range = |kind: Kind| -> Result<Option<(f64, f64)>, ParamError> {
        let Some(arg) = field("range") else {
            return Ok(None);
        };
        let (lo, hi) = arg
            .value
            .split_once("..")
            .ok_or_else(|| (Some(arg.column), "a range is `low..high`".into()))?;
        let bound = |text: &str| -> Result<f64, ParamError> {
            let expr = expr(text).map_err(|message| (Some(arg.column), message))?;
            literal(&expr, kind, Rate::FPS_30)
                .ok_or_else(|| (Some(arg.column), format!("`{text}` is not {}", kind.name())))
        };
        Ok(Some((bound(lo)?, bound(hi)?)))
    };
    let mut written = None;
    let mut def = match ty.value.as_str() {
        kind @ ("number" | "angle" | "time") => {
            let kind_of = if kind == "time" {
                Kind::Time
            } else {
                Kind::Number
            };
            let (value, expr) = match default {
                Some(arg) => {
                    let expr = expr(&arg.value).map_err(|message| (Some(arg.column), message))?;
                    let value = literal(&expr, kind_of, Rate::FPS_30).ok_or_else(|| {
                        (
                            Some(arg.column),
                            format!("the default is {}", kind_of.name()),
                        )
                    })?;
                    (value, Some(expr))
                }
                None => (0.0, None),
            };
            written = expr;
            let mut def = if kind == "time" {
                ParamDef::time(&name.value, value)
            } else {
                ParamDef::number(&name.value, value)
            };
            if kind == "angle" {
                def = def.unit("degrees");
            }
            if kind == "time" {
                def = def.unit("seconds");
            }
            if let Some((lo, hi)) = range(kind_of)? {
                if !(lo..=hi).contains(&value) {
                    return Err((
                        None,
                        format!("the default of `{}` is outside its range", name.value),
                    ));
                }
                def = def.range(lo, hi);
            }
            def
        }
        "switch" => ParamDef::toggle(&name.value, default.is_some_and(|a| a.value == "true")),
        "color" => {
            let color = match default {
                Some(arg) => Rgba::parse(&arg.value).ok_or_else(|| {
                    (
                        Some(arg.column),
                        format!("`{}` is not a color like #ff8800", arg.value),
                    )
                })?,
                None => Rgba::WHITE,
            };
            ParamDef::color(&name.value, color)
        }
        "choice" => {
            let options = field("options")
                .ok_or_else(|| (Some(ty.column), "a choice needs `options=a|b|c`".into()))?;
            let options: Vec<&str> = options.value.split('|').collect();
            let mut def = ParamDef::choice(&name.value, &options);
            if let Some(arg) = default {
                if !options.contains(&arg.value.as_str()) {
                    return Err((
                        Some(arg.column),
                        format!("the default is one of {}", options.join(", ")),
                    ));
                }
                def.default = Value::Enum(arg.value.clone());
            }
            def
        }
        other => {
            return Err((Some(ty.column), format!("`{other}` is not a parameter type; use number, time, angle, color, choice, or switch")));
        }
    };
    if let Some(doc) = field("doc") {
        def = def.doc(&doc.value);
    }
    Ok(LookParam {
        def,
        default: written,
    })
}

fn val(arg: &Arg) -> Result<Val, String> {
    let text = arg.value.as_str();
    if arg.quoted {
        return Ok(Val::Word(text.to_owned()));
    }
    if let Some(inner) = text.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
        let keys = inner
            .split_whitespace()
            .map(|key| {
                let parts: Vec<&str> = key.split(':').collect();
                let (at, value, interp) = match parts[..] {
                    [at, value] => (at, value, Interp::Linear),
                    [at, value, interp] => (
                        at,
                        value,
                        Interp::parse(interp).ok_or_else(|| format!("unknown interpolation `{interp}`; use linear, hold, ease-in, ease-out, ease, or a curve's x1,y1,x2,y2"))?,
                    ),
                    _ => return Err(format!("keyframe `{key}` should read time:value or time:value:interp")),
                };
                Ok(Key { at: expr(at)?, value: expr(value)?, interp })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if keys.is_empty() {
            return Err("an empty keyframe list".into());
        }
        return Ok(Val::Keys(keys));
    }
    // A word that is no expression: a choice, a switch, or a color.
    let word = text.starts_with('#')
        || matches!(text, "true" | "false")
        || (text.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && !text.contains(['+', '*', '/', '(', '$']));
    if word {
        return Ok(Val::Word(text.to_owned()));
    }
    // A lone `$param` of a word kind stays a word.
    match expr(text)? {
        Expr::Param(name) => Ok(Val::Word(format!("${name}"))),
        other => Ok(Val::Expr(other)),
    }
}

/// Read an expression.
pub fn expr(text: &str) -> Result<Expr, String> {
    struct P<'a> {
        s: &'a [u8],
        i: usize,
        text: &'a str,
    }
    impl P<'_> {
        fn err(&self, what: &str) -> String {
            format!("`{}`: {what}", self.text)
        }
        fn peek(&self) -> Option<u8> {
            self.s.get(self.i).copied()
        }
        fn sum(&mut self) -> Result<Expr, String> {
            let mut left = self.product()?;
            while let Some(op @ (b'+' | b'-')) = self.peek() {
                self.i += 1;
                let right = self.product()?;
                left = Expr::Op(op as char, Box::new(left), Box::new(right));
            }
            Ok(left)
        }
        fn product(&mut self) -> Result<Expr, String> {
            let mut left = self.unary()?;
            while let Some(op @ (b'*' | b'/')) = self.peek() {
                self.i += 1;
                let right = self.unary()?;
                left = Expr::Op(op as char, Box::new(left), Box::new(right));
            }
            Ok(left)
        }
        fn unary(&mut self) -> Result<Expr, String> {
            match self.peek() {
                Some(b'-') => {
                    self.i += 1;
                    Ok(Expr::Neg(Box::new(self.unary()?)))
                }
                Some(b'(') => {
                    self.i += 1;
                    let inner = self.sum()?;
                    if self.peek() != Some(b')') {
                        return Err(self.err("missing `)`"));
                    }
                    self.i += 1;
                    Ok(inner)
                }
                Some(b'$') => {
                    self.i += 1;
                    let start = self.i;
                    while self
                        .peek()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
                    {
                        self.i += 1;
                    }
                    if start == self.i {
                        return Err(self.err("`$` names a parameter"));
                    }
                    let name = String::from_utf8_lossy(&self.s[start..self.i]).into_owned();
                    if self.peek() != Some(b'[') {
                        return Ok(Expr::Param(name));
                    }
                    self.i += 1;
                    let end = self.s[self.i..]
                        .iter()
                        .position(|c| *c == b']')
                        .ok_or_else(|| self.err("missing `]`"))?;
                    let numbers = std::str::from_utf8(&self.s[self.i..self.i + end])
                        .ok()
                        .and_then(|list| {
                            list.split(',')
                                .map(|n| n.trim().parse().ok().filter(|n: &f64| n.is_finite()))
                                .collect::<Option<Vec<f64>>>()
                        })
                        .ok_or_else(|| {
                            self.err(
                                "a choice picks from numbers, one for each option: `$name[1,-1]`",
                            )
                        })?;
                    self.i += end + 1;
                    Ok(Expr::Pick(name, numbers))
                }
                Some(c) if c.is_ascii_digit() || c == b'.' => {
                    let start = self.i;
                    while self.peek().is_some_and(|c| c.is_ascii_digit() || c == b'.') {
                        self.i += 1;
                    }
                    let number: f64 = std::str::from_utf8(&self.s[start..self.i])
                        .ok()
                        .and_then(|t| t.parse().ok())
                        .filter(|n: &f64| n.is_finite())
                        .ok_or_else(|| self.err("not a number"))?;
                    Ok(match self.peek() {
                        Some(b'f') => {
                            self.i += 1;
                            Expr::Frames(number)
                        }
                        Some(b's') => {
                            self.i += 1;
                            Expr::Seconds(number)
                        }
                        Some(b'%') => {
                            self.i += 1;
                            Expr::Percent(number / 100.0)
                        }
                        _ => Expr::Number(number),
                    })
                }
                _ => Err(self.err("expected a number, a time, `$param`, or `(`")),
            }
        }
    }
    let mut p = P {
        s: text.as_bytes(),
        i: 0,
        text,
    };
    let e = p.sum()?;
    if p.i != text.len() {
        return Err(p.err("unexpected text after the expression"));
    }
    Ok(e)
}

/// An expression's value when it uses no parameters, as `kind`.
fn literal(expr: &Expr, kind: Kind, rate: Rate) -> Option<f64> {
    let env = Env {
        values: BTreeMap::new(),
        keys: BTreeMap::new(),
        times: BTreeSet::new(),
        options: BTreeMap::new(),
        rate,
        span: None,
    };
    match env.eval(expr).ok()? {
        (value, k) if k == kind => Some(value),
        _ => None,
    }
}

impl Look {
    /// Whether `other` defines the same look, however it is written and
    /// wherever it was read from.
    pub fn same(&self, other: &Look) -> bool {
        let bare = |look: &Look| {
            let mut look = Look {
                source: String::new(),
                text: String::new(),
                ..look.clone()
            };
            for line in &mut look.lines {
                let (Line::Set { line, .. } | Line::Fx { line, .. } | Line::Mask { line, .. }) =
                    line;
                *line = 0;
            }
            look
        };
        bare(self) == bare(other)
    }

    /// Check that expressions use declared parameters and give the kind
    /// each place needs.
    fn check_expressions(&self) -> Result<(), LookError> {
        let kinds = Kinds {
            of: self
                .params
                .iter()
                .map(|p| {
                    let kind = match p.def.ty {
                        ParamType::Number => Some(Kind::Number),
                        ParamType::Time => Some(Kind::Time),
                        _ => None,
                    };
                    (p.def.name.as_str(), kind)
                })
                .collect(),
            options: self
                .params
                .iter()
                .filter_map(|p| match &p.def.ty {
                    ParamType::Enum(options) => Some((p.def.name.as_str(), options.len())),
                    _ => None,
                })
                .collect(),
        };
        let key_kind = if self.on == On::Transition {
            Kind::Percent
        } else {
            Kind::Time
        };
        let fail = |line: usize, message: String| LookError {
            source: self.source.clone(),
            line,
            column: 1,
            message,
        };
        let check = |line: usize, value: &Val, want: Kind| -> Result<(), LookError> {
            match value {
                Val::Expr(e) => expect(e, &kinds, want).map_err(|m| fail(line, m)),
                Val::Keys(keys) => keys.iter().try_for_each(|key| {
                    expect(&key.at, &kinds, key_kind).map_err(|m| fail(line, m))?;
                    expect(&key.value, &kinds, want).map_err(|m| fail(line, m))
                }),
                Val::Word(word) => match word.strip_prefix('$') {
                    Some(name) if !kinds.of.contains_key(name) => {
                        Err(fail(line, format!("unknown parameter `${name}`")))
                    }
                    _ => Ok(()),
                },
            }
        };
        for line in &self.lines {
            match line {
                Line::Set {
                    prop, value, line, ..
                } => {
                    // A lone `$param` is the parameter's own value: of the property's kind.
                    let given = match value {
                        Val::Word(word) => word
                            .strip_prefix('$')
                            .and_then(|name| self.params.iter().find(|p| p.def.name == name)),
                        _ => None,
                    };
                    if let Some(given) = given {
                        let how = PROPS
                            .iter()
                            .find(|(p, _)| p == prop)
                            .map_or(Mix::Add, |(_, how)| *how);
                        let fits = match how {
                            Mix::Switch => given.def.ty == ParamType::Bool,
                            Mix::Color => given.def.ty == ParamType::Color,
                            Mix::Add | Mix::Multiply => {
                                matches!(given.def.ty, ParamType::Number | ParamType::Time)
                            }
                        };
                        if !fits {
                            return Err(fail(
                                *line,
                                format!(
                                    "`{prop}` cannot be `${}`, which is no {}",
                                    given.def.name,
                                    match how {
                                        Mix::Switch => "switch",
                                        Mix::Color => "color",
                                        Mix::Add | Mix::Multiply => "number",
                                    }
                                ),
                            ));
                        }
                    }
                    check(*line, value, Kind::Number)?;
                }
                // An effect's numbers are checked against its definition when
                // the look is defined in a catalog; here, only the names.
                Line::Fx { params, line, .. } | Line::Mask { params, line, .. } => {
                    for (_, value) in params {
                        let want = match value {
                            Val::Expr(e) => kind_of(e, &kinds).map_err(|m| fail(*line, m))?,
                            Val::Keys(keys) => {
                                kind_of(&keys[0].value, &kinds).map_err(|m| fail(*line, m))?
                            }
                            Val::Word(_) => Kind::Number,
                        };
                        check(*line, value, want)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether `param` may animate. The keys of an animated parameter become keys of each value
    /// that uses it, so each value has to be a straight line in it, for the same keys with the
    /// same interpolation to draw it exactly: a number, scaled and added to, alone in its
    /// expression, outside the look's own keyframes, and going to something that animates. A
    /// transition has no clip for the keys to count from.
    fn animates(&self, param: &ParamDef, catalog: &Catalog) -> bool {
        if param.ty != ParamType::Number || self.on == On::Transition {
            return false;
        }
        let name = param.name.as_str();
        let alone = |e: &Expr| {
            self.params
                .iter()
                .all(|other| other.def.name == name || degree(e, &other.def.name) == Some(0))
        };
        let straight = |value: &Val, keyed: bool| match value {
            Val::Expr(e) => match degree(e, name) {
                Some(0) => true,
                Some(1) => keyed && alone(e),
                _ => false,
            },
            Val::Keys(keys) => keys
                .iter()
                .all(|key| degree(&key.at, name) == Some(0) && degree(&key.value, name) == Some(0)),
            Val::Word(word) => keyed || word.strip_prefix('$') != Some(name),
        };
        self.lines.iter().all(|line| match line {
            Line::Set { prop, value, .. } => straight(
                value,
                catalog
                    .prop(Domain::Video, prop)
                    .is_some_and(|def| def.animatable),
            ),
            Line::Fx { fx, params, .. } => {
                let def = catalog.fx(fx.as_str());
                params.iter().all(|(target, value)| {
                    let keyed = def
                        .and_then(|def| def.find(target))
                        .is_some_and(|param| param.animatable);
                    straight(value, keyed)
                })
            }
            Line::Mask { params, .. } => params.iter().all(|(target, value)| {
                let keyed = catalog
                    .mask_props()
                    .iter()
                    .any(|prop| prop.name == *target && prop.animatable);
                straight(value, keyed)
            }),
        })
    }

    /// The time parameters that say when a clip's or a title's look happens in its clip, as `hit`
    /// says of a zoom pulse: every keyframe time the look writes moves one for one with each of
    /// them, and nothing else of it reads them. A look with a keyframe no parameter moves, as a
    /// slow push from the clip's first frame has, has none, nor has a transition's.
    pub fn moments(&self) -> Vec<&str> {
        if self.on == On::Transition {
            return Vec::new();
        }
        let (mut times, mut values) = (Vec::new(), Vec::new());
        for line in &self.lines {
            let vals: Vec<&Val> = match line {
                Line::Set { value, .. } => vec![value],
                Line::Fx { params, .. } => params.iter().map(|(_, value)| value).collect(),
                // An outline's keys are at times no parameter moves.
                Line::Mask {
                    shape: MaskShape::Moving(_),
                    ..
                } => return Vec::new(),
                Line::Mask { params, .. } => params.iter().map(|(_, value)| value).collect(),
            };
            for val in vals {
                match val {
                    Val::Expr(e) => values.push(e),
                    Val::Keys(keys) => {
                        for key in keys {
                            times.push(&key.at);
                            values.push(&key.value);
                        }
                    }
                    Val::Word(_) => {}
                }
            }
        }
        if times.is_empty() {
            return Vec::new();
        }
        self.params
            .iter()
            .filter(|param| param.def.ty == ParamType::Time)
            .map(|param| param.def.name.as_str())
            .filter(|name| {
                times.iter().all(|at| slope(at, name) == Some(1.0))
                    && !values.iter().any(|value| mentions(value, name))
            })
            .collect()
    }

    /// Keep the look on the moment of its clip's picture it was on, once the clip's first frame
    /// has come `delta` later in it, as when its head is trimmed or it is split and this is the
    /// second part: each of its [`moments`](Self::moments) in `params` comes `delta` earlier. One
    /// left to its default is written, so that what the default puts at the clip's first frame
    /// stays where that frame was; one that names a marker is a place in the sequence and stays.
    pub fn shift_moments(&self, params: &mut Params, delta: Time, rate: Rate) {
        if delta == Time::ZERO {
            return;
        }
        let defaults = Env {
            values: BTreeMap::new(),
            keys: BTreeMap::new(),
            times: BTreeSet::new(),
            options: BTreeMap::new(),
            rate,
            span: None,
        };
        for name in self.moments() {
            let Some(param) = self.params.iter().find(|param| param.def.name == name) else {
                continue;
            };
            let seconds = match params.get(name) {
                Some(Param::Static(Value::Number(seconds))) => Some(*seconds),
                Some(_) => None,
                None => match &param.default {
                    Some(default) => defaults.number(default).ok(),
                    None => param.def.default.as_number(),
                },
            };
            // In flicks, so that a time on a frame stays on one.
            let Some(at) = seconds.and_then(Time::from_seconds) else {
                continue;
            };
            let moved = Param::Static(Value::Number((at - delta).seconds()));
            if param.def.check(&moved).is_ok() {
                params.insert(name.to_owned(), moved);
            }
        }
    }

    /// The catalog definition that lists the look.
    pub fn def(&self, catalog: &Catalog) -> FxDef {
        let kind = match self.on {
            On::Transition => FxKind::Transition,
            On::Clip | On::Title => FxKind::Effect,
        };
        let mut def = FxDef::new(
            self.id.as_str(),
            kind,
            Domain::Video,
            &format!("{}: {}", self.name, self.doc),
        )
        .category(&self.category)
        .version(self.version, self.version);
        def.engine = Engine::Look;
        def.params = self
            .params
            .iter()
            .map(|p| {
                let mut param = p.def.clone();
                param.animatable = self.animates(&p.def, catalog);
                param
            })
            .collect();
        def
    }

    /// Check the look's effects, versions, and parameters against the
    /// built-in effects of `catalog`.
    pub fn check(&self, catalog: &Catalog) -> Result<(), LookError> {
        let fail = |line: usize, message: String| LookError {
            source: self.source.clone(),
            line,
            column: 1,
            message,
        };
        for line in &self.lines {
            let Line::Fx {
                fx,
                version,
                params,
                line,
                side,
            } = line
            else {
                continue;
            };
            let def = catalog
                .fx(fx.as_str())
                .ok_or_else(|| fail(*line, crate::catalog::unknown("effect", fx.as_str())))?;
            if def.engine == Engine::Look {
                return Err(fail(*line, "looks do not contain other looks".into()));
            }
            if def.kind != FxKind::Effect || def.domain != Domain::Video {
                return Err(fail(*line, format!("`{fx}` is not a picture effect")));
            }
            def.reads(*version)
                .map_err(|message| fail(*line, message))?;
            for (name, value) in params {
                let param = def.find(name).ok_or_else(|| {
                    let known: Vec<&str> = def.params.iter().map(|p| p.name.as_str()).collect();
                    fail(
                        *line,
                        format!(
                            "`{fx}` has no parameter `{name}` (has: {})",
                            known.join(", ")
                        ),
                    )
                })?;
                if param.ty == ParamType::Mask {
                    let Val::Word(mask) = value else {
                        return Err(fail(
                            *line,
                            format!("`{name}` names one of the look's masks"),
                        ));
                    };
                    let known = self.lines.iter().any(|l| matches!(l, Line::Mask { name: m, side: s, .. } if m.as_str() == mask && s == side));
                    if !known {
                        return Err(fail(
                            *line,
                            format!("`{name}={mask}` names no mask of the look"),
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// How `e` goes with the parameter `name`: `Some(0)` not at all, `Some(1)` as a straight line, and
/// `None` as a curve, from multiplying the parameter by itself or dividing by it.
fn degree(e: &Expr, name: &str) -> Option<u32> {
    match e {
        Expr::Param(param) => Some(u32::from(param == name)),
        Expr::Neg(inner) => degree(inner, name),
        Expr::Op(op, a, b) => {
            let (a, b) = (degree(a, name)?, degree(b, name)?);
            match op {
                '+' | '-' => Some(a.max(b)),
                '*' => Some(a + b).filter(|sum| *sum <= 1),
                _ => (b == 0).then_some(a),
            }
        }
        _ => Some(0),
    }
}

/// A look's parameters, as its expressions read them: the kind of each number or time (`None`
/// for another), and how many options each choice has.
struct Kinds<'a> {
    of: BTreeMap<&'a str, Option<Kind>>,
    options: BTreeMap<&'a str, usize>,
}

/// The kind an expression gives, from its parameters' kinds.
fn kind_of(e: &Expr, kinds: &Kinds) -> Result<Kind, String> {
    Ok(match e {
        Expr::Number(_) => Kind::Number,
        Expr::Frames(_) | Expr::Seconds(_) => Kind::Time,
        Expr::Percent(_) => Kind::Percent,
        Expr::Param(name) => match kinds.of.get(name.as_str()) {
            Some(Some(kind)) => *kind,
            Some(None) => return Err(format!("`${name}` is not a number or a time")),
            None => return Err(format!("unknown parameter `${name}`")),
        },
        Expr::Pick(name, numbers) => match kinds.options.get(name.as_str()) {
            Some(count) if *count == numbers.len() => Kind::Number,
            Some(count) => {
                return Err(format!(
                    "`${name}` has {count} options, and picks from as many numbers, not {}",
                    numbers.len()
                ))
            }
            None if kinds.of.contains_key(name.as_str()) => {
                return Err(format!("`${name}` is not a choice"))
            }
            None => return Err(format!("unknown parameter `${name}`")),
        },
        Expr::Neg(inner) => kind_of(inner, kinds)?,
        Expr::Op(op, a, b) => combine(*op, kind_of(a, kinds)?, kind_of(b, kinds)?)?,
    })
}

fn expect(e: &Expr, kinds: &Kinds, want: Kind) -> Result<(), String> {
    let got = kind_of(e, kinds)?;
    if got == want {
        Ok(())
    } else {
        Err(format!(
            "this gives {} where {} is needed",
            got.name(),
            want.name()
        ))
    }
}

/// The kind `a op b` gives.
fn combine(op: char, a: Kind, b: Kind) -> Result<Kind, String> {
    use Kind::*;
    Ok(match (op, a, b) {
        (_, Number, Number) => Number,
        ('+' | '-', x, y) if x == y => x,
        ('*', x, Number) | ('*', Number, x) => x,
        ('/', x, Number) => x,
        ('/', x, y) if x == y => Number,
        (op, a, b) => {
            return Err(format!(
                "cannot {} {} and {}",
                match op {
                    '+' => "add",
                    '-' => "subtract",
                    '*' => "multiply",
                    _ => "divide",
                },
                a.name(),
                b.name()
            ))
        }
    })
}

/// How far `e` moves for each second parameter `name` moves, where that is the same whatever
/// the parameters are: `$hit+$length*0.25` moves 1 with `hit` and 0.25 with `length`, and
/// `$hit*$length` has no one slope in either.
fn slope(e: &Expr, name: &str) -> Option<f64> {
    Some(match e {
        Expr::Number(_)
        | Expr::Frames(_)
        | Expr::Seconds(_)
        | Expr::Percent(_)
        | Expr::Pick(..) => 0.0,
        Expr::Param(param) => f64::from(u8::from(param == name)),
        Expr::Neg(inner) => -slope(inner, name)?,
        Expr::Op(op, a, b) => {
            let (sa, sb) = (slope(a, name)?, slope(b, name)?);
            match op {
                '+' => sa + sb,
                '-' => sa - sb,
                _ if sa == 0.0 && sb == 0.0 => 0.0,
                '*' => match (plain_number(a), plain_number(b)) {
                    (_, Some(k)) if sb == 0.0 => sa * k,
                    (Some(k), _) if sa == 0.0 => k * sb,
                    _ => return None,
                },
                _ => match plain_number(b) {
                    Some(k) if sb == 0.0 && k != 0.0 => sa / k,
                    _ => return None,
                },
            }
        }
    })
}

/// The number `e` is with no parameter in it, where it is a plain number.
fn plain_number(e: &Expr) -> Option<f64> {
    match e {
        Expr::Number(n) => Some(*n),
        Expr::Neg(inner) => plain_number(inner).map(|n| -n),
        _ => None,
    }
}

/// Whether `e` reads parameter `name`.
fn mentions(e: &Expr, name: &str) -> bool {
    match e {
        Expr::Param(param) | Expr::Pick(param, _) => param == name,
        Expr::Neg(inner) => mentions(inner, name),
        Expr::Op(_, a, b) => mentions(a, name) || mentions(b, name),
        _ => false,
    }
}

// ---------------------------------------------------------------- expanding

/// Parameter values and the rate frames count at, while a look expands.
#[derive(Clone)]
struct Env {
    values: BTreeMap<String, Value>,
    /// The parameters that animate, and their keys.
    keys: BTreeMap<String, Vec<Keyframe>>,
    /// The parameters whose numbers are times.
    times: BTreeSet<String>,
    rate: Rate,
    /// A transition's span, which percentages are shares of.
    span: Option<(f64, f64)>,
    /// The options of each choice parameter, which `$name[…]` picks among.
    options: BTreeMap<String, Vec<String>>,
}

impl Env {
    fn eval(&self, e: &Expr) -> Result<(f64, Kind), String> {
        Ok(match e {
            Expr::Number(n) => (*n, Kind::Number),
            Expr::Frames(n) => (n * self.rate.frame_duration().seconds(), Kind::Time),
            Expr::Seconds(n) => (*n, Kind::Time),
            Expr::Percent(n) => (*n, Kind::Percent),
            Expr::Param(name) => match self.values.get(name) {
                Some(Value::Number(n)) if self.times.contains(name) => (*n, Kind::Time),
                Some(Value::Number(n)) => (*n, Kind::Number),
                Some(_) => return Err(format!("`${name}` is not a number")),
                None => return Err(format!("unknown parameter `${name}`")),
            },
            Expr::Pick(name, numbers) => {
                let Some(Value::Enum(choice)) = self.values.get(name) else {
                    return Err(format!("`${name}` is not a choice"));
                };
                let index = self
                    .options
                    .get(name)
                    .and_then(|options| options.iter().position(|o| o == choice))
                    .ok_or_else(|| format!("`${name}` has no option `{choice}`"))?;
                let n = numbers.get(index).ok_or_else(|| {
                    format!("`${name}` picks from fewer numbers than it has options")
                })?;
                (*n, Kind::Number)
            }
            Expr::Neg(inner) => {
                let (v, k) = self.eval(inner)?;
                (-v, k)
            }
            Expr::Op(op, a, b) => {
                let ((x, ka), (y, kb)) = (self.eval(a)?, self.eval(b)?);
                let kind = combine(*op, ka, kb)?;
                let value = match op {
                    '+' => x + y,
                    '-' => x - y,
                    '*' => x * y,
                    _ if y == 0.0 => return Err("division by zero".into()),
                    _ => x / y,
                };
                (value, kind)
            }
        })
    }

    /// A number.
    fn number(&self, e: &Expr) -> Result<f64, String> {
        self.eval(e).map(|(v, _)| v).and_then(|v| {
            if v.is_finite() {
                Ok(v)
            } else {
                Err("not a finite number".into())
            }
        })
    }

    /// A keyframe's time, as clip time: a time, or a share of the span, on the frame nearest where
    /// it falls; and the clip time it falls at.
    fn at(&self, e: &Expr, clip_start: f64) -> Result<(Time, f64), String> {
        let (v, kind) = self.eval(e)?;
        let seconds = match (kind, self.span) {
            (Kind::Percent, Some((start, end))) => start + v * (end - start) - clip_start,
            (Kind::Time, None) => v,
            (kind, _) => return Err(format!("a keyframe's time is not {}", kind.name())),
        };
        Time::from_seconds(seconds)
            .map(|t| self.rate.round(t))
            .map(|at| (at, seconds))
            .ok_or_else(|| "a keyframe's time is out of range".into())
    }

    /// A value as a parameter for `def`.
    fn param(&self, value: &Val, def: &ParamDef, clip_start: f64) -> Result<Param, String> {
        match value {
            Val::Expr(e) => {
                let Some((name, keys)) = self
                    .keys
                    .iter()
                    .find(|(name, _)| degree(e, name) != Some(0))
                else {
                    return Ok(Param::Static(Value::Number(self.number(e)?)));
                };
                let mut env = self.clone();
                keys.iter()
                    .map(|key| {
                        env.values.insert(name.clone(), key.value.clone());
                        Ok(Keyframe {
                            value: Value::Number(env.number(e)?),
                            ..key.clone()
                        })
                    })
                    .collect::<Result<_, String>>()
                    .map(Param::Animated)
            }
            Val::Keys(keys) => {
                // Where each key falls, to the instant, with its value and how it goes on.
                let mut exact: Vec<(f64, f64, Interp)> = Vec::new();
                let mut out: Vec<Keyframe> = Vec::new();
                for key in keys {
                    let (at, seconds) = self.at(&key.at, clip_start)?;
                    let value = self.number(&key.value)?;
                    if exact.last().is_some_and(|(last, ..)| *last > seconds) {
                        return Err(format!("`{}` keyframes go back in time", def.name));
                    }
                    exact.push((seconds, value, key.interp));
                    match out.last_mut() {
                        // Keys that fall on one frame are one key there, going on as the last does.
                        Some(last) if last.at == at => last.interp = key.interp,
                        _ => out.push(Keyframe {
                            at,
                            value: Value::Number(value),
                            interp: key.interp,
                        }),
                    }
                }
                // Keys land on frames, which hold what the look's curve is there and not where the
                // key fell between them: the frames drawn are the look's own. The first and the
                // last hold their own values, which the frames before and after them keep.
                let last = out.len() - 1;
                for (index, key) in out.iter_mut().enumerate() {
                    let value = match index {
                        _ if index == last => exact[exact.len() - 1].1,
                        0 => exact[0].1,
                        _ => along(&exact, key.at.seconds()),
                    };
                    key.value = Value::Number(value);
                }
                if out.len() > MAX_KEYS {
                    return Err(format!(
                        "`{}` expands to more than {MAX_KEYS} keyframes",
                        def.name
                    ));
                }
                Ok(if out.len() == 1 {
                    Param::Static(out.remove(0).value)
                } else {
                    Param::Animated(out)
                })
            }
            Val::Word(word) => {
                if let Some(name) = word.strip_prefix('$') {
                    if let Some(keys) = self.keys.get(name) {
                        return Ok(Param::Animated(keys.clone()));
                    }
                    return self
                        .values
                        .get(name)
                        .cloned()
                        .map(Param::Static)
                        .ok_or_else(|| format!("unknown parameter `${name}`"));
                }
                let value = match &def.ty {
                    ParamType::Bool => Value::Bool(word == "true"),
                    ParamType::Color => Value::Color(
                        Rgba::parse(word).ok_or_else(|| format!("`{word}` is not a color"))?,
                    ),
                    ParamType::Enum(_) => Value::Enum(word.clone()),
                    ParamType::Number | ParamType::Time => {
                        return Err(format!("`{}` expects a number, not `{word}`", def.name));
                    }
                    _ => Value::Text(word.clone()),
                };
                Ok(Param::Static(value))
            }
        }
    }
}

/// The value keys at clip times `exact` give at `t`: each going to the next as it says.
fn along(exact: &[(f64, f64, Interp)], t: f64) -> f64 {
    let after = exact.partition_point(|(at, ..)| *at <= t);
    let Some(&(from, value, interp)) = after.checked_sub(1).and_then(|i| exact.get(i)) else {
        return exact.first().map_or(0.0, |(_, value, _)| *value);
    };
    match exact.get(after) {
        Some(&(to, next, _)) => value + (next - value) * interp.curve((t - from) / (to - from)),
        None => value,
    }
}

/// Where a clip look's times count from: the clip's start, in sequence
/// seconds, and the sequence's markers, which a time may name.
type Anchor<'a> = (f64, &'a [Marker]);

/// The parameters an effect instance gives a look: its own values, else
/// the look's defaults, at `rate`. A time that names a marker is the time
/// from `anchor`'s start to it; a transition has no anchor.
fn env(
    look: &Look,
    params: &Params,
    rate: Rate,
    span: Option<(f64, f64)>,
    anchor: Option<Anchor>,
    catalog: &Catalog,
) -> Result<Env, String> {
    let mut values = BTreeMap::new();
    let mut animated = BTreeMap::new();
    let defaults = Env {
        values: BTreeMap::new(),
        keys: BTreeMap::new(),
        times: BTreeSet::new(),
        options: BTreeMap::new(),
        rate,
        span: None,
    };
    for param in &look.params {
        let value = match params.get(&param.def.name) {
            Some(Param::Static(Value::Text(marker))) if param.def.ty == ParamType::Time => {
                let (start, markers) = anchor.ok_or_else(|| {
                    format!(
                        "`{}`: a transition's times do not name markers",
                        param.def.name
                    )
                })?;
                let marker = markers
                    .iter()
                    .find(|m| m.id == marker.as_str())
                    .ok_or_else(|| format!("`{}`: no marker `{marker}`", param.def.name))?;
                Value::Number(marker.at.seconds() - start)
            }
            Some(Param::Static(value)) => value.clone(),
            Some(Param::Expr(_)) => {
                return Err(format!(
                    "`{}` of a look takes a number or keyframes, not an expression",
                    param.def.name
                ));
            }
            Some(Param::Animated(keys)) => {
                if !look.animates(&param.def, catalog) {
                    return Err(format!("`{}` cannot be animated", param.def.name));
                }
                animated.insert(param.def.name.clone(), keys.clone());
                continue;
            }
            None => match &param.default {
                Some(e) => Value::Number(defaults.number(e)?),
                None => param.def.default.clone(),
            },
        };
        values.insert(param.def.name.clone(), value);
    }
    let times = look
        .params
        .iter()
        .filter(|p| p.def.ty == ParamType::Time)
        .map(|p| p.def.name.clone())
        .collect();
    let options = look
        .params
        .iter()
        .filter_map(|p| match &p.def.ty {
            ParamType::Enum(options) => Some((p.def.name.clone(), options.clone())),
            _ => None,
        })
        .collect();
    Ok(Env {
        values,
        keys: animated,
        times,
        options,
        rate,
        span,
    })
}

/// A look's parts for one clip.
#[derive(Default)]
struct Parts {
    props: Vec<(String, Param)>,
    effects: Vec<Effect>,
    masks: Vec<Mask>,
}

/// What `look` adds to a clip on `side`, starting at sequence time
/// `clip_start`; its masks are named apart from `taken`.
fn parts(
    look: &Look,
    env: &Env,
    side: Side,
    catalog: &Catalog,
    clip_start: f64,
    taken: &[Id],
    tag: &str,
) -> Result<Parts, String> {
    let mut parts = Parts::default();
    let mut names: BTreeMap<String, Id> = BTreeMap::new();
    let start = if env.span.is_some() { clip_start } else { 0.0 };
    for line in &look.lines {
        if let Line::Mask {
            side: s,
            name,
            shape,
            mode,
            inverted,
            params,
            ..
        } = line
        {
            if *s != side {
                continue;
            }
            let mut fresh = format!("{tag}{name}");
            let mut n = 2;
            while taken
                .iter()
                .chain(parts.masks.iter().map(|m| &m.name))
                .any(|t| t.as_str() == fresh)
            {
                fresh = format!("{tag}{name}{n}");
                n += 1;
            }
            let id = Id::new(fresh).map_err(|e| e.to_string())?;
            names.insert(name.to_string(), id.clone());
            let mut mask = Mask::new(id, shape.clone());
            mask.mode = *mode;
            mask.inverted = *inverted;
            for (key, value) in params {
                let def = catalog
                    .mask_props()
                    .iter()
                    .find(|p| p.name == *key)
                    .ok_or_else(|| format!("masks have no `{key}`"))?;
                mask.params
                    .insert(key.clone(), env.param(value, def, start)?);
            }
            parts.masks.push(mask);
        }
    }
    for line in &look.lines {
        match line {
            Line::Set {
                side: s,
                prop,
                value,
                ..
            } if *s == side => {
                let def = catalog
                    .prop(Domain::Video, prop)
                    .ok_or_else(|| format!("no property `{prop}`"))?;
                let mut param = env.param(value, def, start)?;
                // A transition's color is the clip's over the transition alone: held from its
                // start to its end, where [`apply`] has the clip's own take over again.
                if let (Some((from, to)), Param::Static(color @ Value::Color(_))) =
                    (env.span, &param)
                {
                    let key = |at: f64| Keyframe {
                        at: Time::from_seconds(at - clip_start).unwrap_or(Time::ZERO),
                        value: color.clone(),
                        interp: Interp::Hold,
                    };
                    param = Param::Animated(vec![key(from), key(to)]);
                }
                parts.props.push((prop.clone(), param));
            }
            Line::Fx {
                side: s,
                fx,
                version,
                params,
                ..
            } if *s == side => {
                let def = catalog
                    .fx(fx.as_str())
                    .ok_or_else(|| crate::catalog::unknown("effect", fx.as_str()))?;
                let mut set = Params::new();
                for (name, value) in params {
                    let param = def
                        .find(name)
                        .ok_or_else(|| format!("`{fx}` has no parameter `{name}`"))?;
                    let mut value = env.param(value, param, start)?;
                    if param.ty == ParamType::Mask
                        && let Param::Static(Value::Text(local)) = &value
                    {
                        let id = names
                            .get(local)
                            .ok_or_else(|| format!("no mask `{local}` in the look"))?;
                        value = Param::Static(Value::Text(id.to_string()));
                    }
                    param
                        .check(&value)
                        .map_err(|message| format!("`{fx}`: {message}"))?;
                    set.insert(name.clone(), value);
                }
                parts.effects.push(Effect {
                    fx: fx.clone(),
                    version: *version,
                    enabled: true,
                    params: set,
                });
            }
            _ => {}
        }
    }
    Ok(parts)
}

/// Put `parts` on `clip`: its properties combined with the clip's own, its
/// masks after the clip's, and its effects at `at` in the stack.
fn apply(clip: &mut Clip, parts: Parts, at: usize, catalog: &Catalog) -> Result<(), String> {
    for (prop, look) in parts.props {
        let how = PROPS
            .iter()
            .find(|(name, _)| *name == prop)
            .map_or(Mix::Add, |(_, how)| *how);
        if let (Mix::Color, Param::Animated(held)) = (how, &look) {
            let own = match clip.props.get(&prop) {
                Some(Param::Static(own)) => own.clone(),
                None => catalog
                    .prop(Domain::Video, &prop)
                    .map_or(Value::Color(Rgba::WHITE), |d| d.default.clone()),
                Some(_) => {
                    return Err(format!(
                        "clip `{}`: `{prop}` is animated, and a transition that sets it cannot go on top; take its keyframes off",
                        clip.id
                    ))
                }
            };
            let (Some(first), Some(last)) = (held.first(), held.last()) else {
                continue;
            };
            let mut keys = Vec::new();
            if first.at > Time::ZERO {
                keys.push(Keyframe {
                    at: Time::ZERO,
                    value: own.clone(),
                    interp: Interp::Hold,
                });
            }
            keys.push(first.clone());
            keys.push(Keyframe {
                value: own,
                ..last.clone()
            });
            clip.props.insert(prop, Param::Animated(keys));
            continue;
        }
        if matches!(how, Mix::Switch | Mix::Color) {
            clip.props.insert(prop, look);
            continue;
        }
        let multiply = how == Mix::Multiply;
        let own = clip.props.get(&prop).cloned().unwrap_or_else(|| {
            Param::Static(
                catalog
                    .prop(Domain::Video, &prop)
                    .map_or(Value::Number(if multiply { 1.0 } else { 0.0 }), |d| {
                        d.default.clone()
                    }),
            )
        });
        let mixed = mix(&own, &look, multiply).ok_or_else(|| {
            format!(
                "clip `{}`: `{prop}` is an expression, and a look that animates it cannot go on top; write its keyframes, or take the look off",
                clip.id
            )
        })?;
        clip.props.insert(prop, mixed);
    }
    clip.masks.extend(parts.masks);
    let at = at.min(clip.effects.len());
    clip.effects.splice(at..at, parts.effects);
    Ok(())
}

/// The clip's own value and a look's, added or multiplied; composes expressions with
/// keyframes by lowering the keyframe curve into an exact expression AST.
fn mix(own: &Param, look: &Param, multiply: bool) -> Option<Param> {
    let op_char = if multiply { '*' } else { '+' };
    let op = |a: f64, b: f64| if multiply { a * b } else { a + b };
    let number = |v: &Value| v.as_number().unwrap_or(0.0);
    Some(match (own, look) {
        (Param::Expr(expression), Param::Static(by))
        | (Param::Static(by), Param::Expr(expression)) => {
            Param::Expr(expression.with(op_char, number(by)))
        }
        (Param::Expr(expression), Param::Animated(keys)) => {
            let curve = crate::expr::Expression::from_keyframes(keys)?;
            Param::Expr(expression.combine(op_char, &curve))
        }
        (Param::Animated(keys), Param::Expr(expression)) => {
            let curve = crate::expr::Expression::from_keyframes(keys)?;
            Param::Expr(curve.combine(op_char, expression))
        }
        (Param::Expr(a), Param::Expr(b)) => Param::Expr(a.combine(op_char, b)),
        (Param::Static(a), Param::Static(b)) => {
            Param::Static(Value::Number(op(number(a), number(b))))
        }
        (Param::Static(a), Param::Animated(keys)) | (Param::Animated(keys), Param::Static(a)) => {
            Param::Animated(
                keys.iter()
                    .map(|k| Keyframe {
                        value: Value::Number(op(number(&k.value), number(a))),
                        ..k.clone()
                    })
                    .collect(),
            )
        }
        (Param::Animated(a), Param::Animated(b)) => {
            let mut times: Vec<(Time, Interp)> =
                a.iter().chain(b).map(|k| (k.at, k.interp)).collect();
            times.sort_by_key(|(t, _)| *t);
            times.dedup_by_key(|(t, _)| *t);
            times.truncate(MAX_KEYS);
            Param::Animated(
                times
                    .into_iter()
                    .map(|(at, interp)| Keyframe {
                        at,
                        value: Value::Number(op(
                            number(&own.value_at(at)),
                            number(&look.value_at(at)),
                        )),
                        interp,
                    })
                    .collect(),
            )
        }
    })
}

/// Expand every look in `project` into the built-in effects, properties,
/// masks, and transitions it stands for, as drawing needs.
pub fn expand(project: &Project, catalog: &Catalog) -> Result<Project, String> {
    if !uses_looks(project, catalog) {
        return Ok(project.clone());
    }
    let mut out = project.clone();
    for sequence in &mut out.sequences {
        let rate = sequence.rate;
        let markers = sequence.markers.clone();
        for track in &mut sequence.tracks {
            // Transitions first: they change the clips either side.
            for index in 0..track.transitions.len() {
                let transition = track.transitions[index].clone();
                let Some(look) = catalog.look(transition.fx.as_str(), transition.version) else {
                    continue;
                };
                let (Some(from), Some(to)) = (
                    track.clip_index(transition.from.as_str()),
                    track.clip_index(transition.to.as_str()),
                ) else {
                    continue;
                };
                let cut = track.clips[from].end();
                let (before, after) = transition.split_at_cut(rate);
                let span = ((cut - before).seconds(), (cut + after).seconds());
                let env = env(look, &transition.params, rate, Some(span), None, catalog)
                    .map_err(|e| format!("`{}`: {e}", transition.id))?;
                for (side, index) in [(Side::A, from), (Side::B, to)] {
                    let clip = &mut track.clips[index];
                    let taken: Vec<Id> = clip.masks.iter().map(|m| m.name.clone()).collect();
                    let tag = format!("{}_", transition.id);
                    let parts = parts(
                        look,
                        &env,
                        side,
                        catalog,
                        clip.start.seconds(),
                        &taken,
                        &tag,
                    )
                    .map_err(|e| format!("`{}`: {e}", transition.id))?;
                    let end = clip.effects.len();
                    apply(clip, parts, end, catalog)?;
                }
                // Both clips show across the cut, the incoming one over the
                // outgoing, as the look's lines draw them.
                let t = &mut track.transitions[index];
                t.fx = Id::new(STACK).expect("`stack` is a valid id");
                t.version = 1;
                t.params.clear();
            }
            for clip in &mut track.clips {
                let mut index = 0;
                while index < clip.effects.len() {
                    let effect = &clip.effects[index];
                    let Some(look) = catalog.look(effect.fx.as_str(), effect.version) else {
                        index += 1;
                        continue;
                    };
                    let effect = clip.effects.remove(index);
                    if !effect.enabled {
                        continue;
                    }
                    let parts = flatten(look, &effect, clip, index, rate, &markers, catalog)
                        .map_err(|e| format!("`{}`: {e}", clip.id))?;
                    let added = parts.effects.len();
                    apply(clip, parts, index, catalog)?;
                    index += added;
                }
            }
        }
    }
    Ok(out)
}

/// The transition a look's transition expands to: both clips over the
/// cut, the incoming one drawn over the outgoing.
pub const STACK: &str = "stack";

/// What the look `effect` at `index` among `clip`'s effects adds to it.
fn flatten(
    look: &Look,
    effect: &Effect,
    clip: &Clip,
    index: usize,
    rate: Rate,
    markers: &[Marker],
    catalog: &Catalog,
) -> Result<Parts, String> {
    if look.on == On::Title
        && !matches!(&clip.content, Content::Generator { fx, .. } if fx == "title")
    {
        return Err(format!("`{}` is a look for titles", look.id));
    }
    let anchor = (clip.start.seconds(), markers);
    let env = env(look, &effect.params, rate, None, Some(anchor), catalog)?;
    let taken: Vec<Id> = clip.masks.iter().map(|m| m.name.clone()).collect();
    parts(
        look,
        &env,
        Side::Clip,
        catalog,
        clip.start.seconds(),
        &taken,
        &format!("fx{index}_"),
    )
}

/// Replace the look at `index` among `clip`'s effects with what it expands
/// to, for hand tuning; the rest of the clip stays as it is. `markers` are
/// its sequence's, which the look's times may name.
pub fn flatten_into(
    clip: &mut Clip,
    index: usize,
    rate: Rate,
    markers: &[Marker],
    catalog: &Catalog,
) -> Result<(), String> {
    let effect = clip
        .effects
        .get(index)
        .cloned()
        .ok_or_else(|| format!("`{}` has no effect {index}", clip.id))?;
    let look = catalog
        .look(effect.fx.as_str(), effect.version)
        .ok_or_else(|| format!("`{}@{}` is not a look", effect.fx, effect.version))?;
    let parts = flatten(look, &effect, clip, index, rate, markers, catalog)?;
    clip.effects.remove(index);
    apply(clip, parts, index, catalog)
}

fn uses_looks(project: &Project, catalog: &Catalog) -> bool {
    project
        .sequences
        .iter()
        .flat_map(|s| &s.tracks)
        .any(|track| {
            let look = |fx: &Id| {
                catalog
                    .fx(fx.as_str())
                    .is_some_and(|def| def.engine == Engine::Look)
            };
            track.transitions.iter().any(|t| look(&t.fx))
                || track
                    .clips
                    .iter()
                    .flat_map(|c| &c.effects)
                    .any(|e| look(&e.fx))
        })
}

/// Where a project in `directory` keeps its own looks.
pub fn project_looks(directory: &std::path::Path) -> std::path::PathBuf {
    directory.join(".kerf").join("looks")
}

/// Build a scoped [`Arc<Catalog>`](std::sync::Arc) containing the bundled catalog plus the
/// project-local looks in `directory`.
pub fn load_project_catalog(
    directory: &std::path::Path,
) -> Result<std::sync::Arc<Catalog>, String> {
    let looks = read_dir(&project_looks(directory))?;
    Catalog::with_looks(looks)
}

/// Project-scoped catalog holder that layers `<directory>/.kerf/looks/*.kerflook` on top of
/// [`Catalog::bundled`] and reloads only when that folder's stamp changes.
///
/// Cheap to clone (`Arc`-backed): all workers for one project share the same cache while
/// remaining completely isolated from other projects running concurrently in the same process.
#[derive(Clone, Debug)]
pub struct ProjectCatalog {
    inner: std::sync::Arc<ProjectCatalogInner>,
}

#[derive(Debug)]
struct ProjectCatalogInner {
    directory: std::path::PathBuf,
    folder: std::path::PathBuf,
    reload_lock: std::sync::Mutex<()>,
    state: std::sync::RwLock<ProjectCatalogState>,
}

#[derive(Debug)]
struct ProjectCatalogState {
    stamp: Option<Stamp>,
    catalog: std::sync::Arc<Catalog>,
}

impl ProjectCatalog {
    /// Create a project-scoped catalog for `directory` initialized to [`Catalog::bundled_arc`].
    /// Call [`Self::refresh`] or [`Self::reload`] (or use [`Self::open`]) to load looks from disk.
    pub fn new(directory: &std::path::Path) -> Self {
        Self {
            inner: std::sync::Arc::new(ProjectCatalogInner {
                directory: directory.to_path_buf(),
                folder: project_looks(directory),
                reload_lock: std::sync::Mutex::new(()),
                state: std::sync::RwLock::new(ProjectCatalogState {
                    stamp: None,
                    catalog: Catalog::bundled_arc(),
                }),
            }),
        }
    }

    /// Create a project-scoped catalog for `directory` and load its looks immediately.
    pub fn open(directory: &std::path::Path) -> Result<Self, String> {
        let catalog = Self::new(directory);
        catalog.reload()?;
        Ok(catalog)
    }

    /// The project root directory this catalog belongs to.
    pub fn project_dir(&self) -> &std::path::Path {
        &self.inner.directory
    }

    /// The looks folder this catalog watches (`<directory>/.kerf/looks`).
    pub fn looks_dir(&self) -> &std::path::Path {
        &self.inner.folder
    }

    /// Current catalog snapshot without touching disk.
    pub fn current(&self) -> std::sync::Arc<Catalog> {
        std::sync::Arc::clone(
            &self
                .inner
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .catalog,
        )
    }

    /// Unconditionally read the project's looks folder and update the stored catalog.
    /// On error, the previously loaded catalog stays intact.
    pub fn reload(&self) -> Result<std::sync::Arc<Catalog>, String> {
        let _guard = self
            .inner
            .reload_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Taken before reading, so a look added meanwhile is read next time.
        let current_stamp = stamp(&self.inner.folder);
        let looks = read_dir(&self.inner.folder)?;
        let catalog = Catalog::with_looks(looks)?;
        let mut state = self
            .inner
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.stamp = Some(current_stamp);
        state.catalog = std::sync::Arc::clone(&catalog);
        Ok(catalog)
    }

    /// Reload only when `<directory>/.kerf/looks` changed since the last load, returning
    /// `(catalog, refreshed)`. On read or check error, the last valid catalog stays intact.
    pub fn refresh(&self) -> Result<(std::sync::Arc<Catalog>, bool), String> {
        let fast_stamp = stamp(&self.inner.folder);
        {
            let state = self
                .inner
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.stamp.as_ref() == Some(&fast_stamp) {
                return Ok((std::sync::Arc::clone(&state.catalog), false));
            }
        }
        let _guard = self
            .inner
            .reload_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Re-check after acquiring the reload lock to avoid stale overwrites under concurrent refresh.
        let current_stamp = stamp(&self.inner.folder);
        {
            let state = self
                .inner
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.stamp.as_ref() == Some(&current_stamp) {
                return Ok((std::sync::Arc::clone(&state.catalog), false));
            }
        }
        let looks = read_dir(&self.inner.folder)?;
        let catalog = Catalog::with_looks(looks)?;
        let mut state = self
            .inner
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.stamp = Some(current_stamp);
        state.catalog = std::sync::Arc::clone(&catalog);
        Ok((catalog, true))
    }

    /// Refresh from disk when changed, falling back to the last valid catalog on error.
    pub fn refresh_or_current(&self) -> std::sync::Arc<Catalog> {
        match self.refresh() {
            Ok((catalog, _)) => catalog,
            Err(_) => self.current(),
        }
    }
}

/// A looks folder's files: name, length, and when each last changed.
#[derive(Debug)]
enum Stamp {
    Entries(Vec<(std::ffi::OsString, u64, Option<std::time::SystemTime>)>),
    /// Directory or entry metadata could not be read; never matches any prior stamp so
    /// [`ProjectCatalog::refresh`] retries and surfaces real I/O errors via [`read_dir`].
    Unreadable,
}

impl PartialEq for Stamp {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Entries(a), Self::Entries(b)) => a == b,
            _ => false,
        }
    }
}

fn stamp(folder: &std::path::Path) -> Stamp {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Stamp::Entries(Vec::new());
        }
        Err(_) => return Stamp::Unreadable,
    };
    let mut files = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return Stamp::Unreadable;
        };
        let name = entry.file_name();
        if !std::path::Path::new(&name)
            .extension()
            .is_some_and(|e| e == "kerflook")
        {
            continue;
        }
        // Follow symlinks consistently with `read_dir` -> `std::fs::read_to_string`.
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            return Stamp::Unreadable;
        };
        files.push((name, meta.len(), meta.modified().ok()));
    }
    files.sort();
    Stamp::Entries(files)
}

/// Read the look files of a folder (`*.kerflook`), in name order.
pub fn read_dir(dir: &std::path::Path) -> Result<Vec<Look>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", dir.display())),
    };
    let mut paths: Vec<_> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "kerflook"))
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|path| {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            read(&text, &path.display().to_string()).map_err(|e| e.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_look_expands_where_it_applies() {
        let catalog = Catalog::bundled();
        let rate = Rate::FPS_24;
        let r#gen = |fx: &str| Content::Generator {
            fx: Id::new(fx).unwrap(),
            version: 1,
            params: Params::new(),
        };
        let looks: Vec<&Look> = catalog.looks().collect();
        assert!(looks.len() >= 12, "{}", looks.len());
        for look in looks {
            let mut project = Project::new("p");
            let mut sequence = crate::Sequence {
                buses: Vec::new(),
                id: Id::new("s1").unwrap(),
                name: "s1".into(),
                rate,
                drop_frame: false,
                width: 320,
                height: 180,
                sample_rate: 48_000,
                color: Default::default(),
                start: Time::ZERO,
                tracks: Vec::new(),
                markers: Vec::new(),
            };
            let mut track = crate::Track::new(Id::new("V1").unwrap(), crate::TrackKind::Video);
            let effect = Effect {
                fx: look.id.clone(),
                version: look.version,
                enabled: true,
                params: Params::new(),
            };
            let content = if look.on == On::Title {
                r#gen("title")
            } else {
                r#gen("solid")
            };
            let mut first = Clip::new(
                Id::new("c1").unwrap(),
                content.clone(),
                Time::ZERO,
                rate.time_of(48),
            );
            let second = Clip::new(
                Id::new("c2").unwrap(),
                content,
                rate.time_of(48),
                rate.time_of(48),
            );
            if look.on == On::Transition {
                track.transitions.push(crate::Transition {
                    id: Id::new("t1").unwrap(),
                    from: first.id.clone(),
                    to: second.id.clone(),
                    fx: look.id.clone(),
                    version: look.version,
                    duration: rate.time_of(12),
                    align: crate::Align::default(),
                    params: Params::new(),
                });
            } else {
                first.effects.push(effect);
            }
            track.clips.push(first);
            track.clips.push(second);
            sequence.tracks.push(track);
            project.sequences.push(sequence);
            let expanded = expand(&project, catalog).unwrap_or_else(|e| panic!("{}: {e}", look.id));
            let track = &expanded.sequences[0].tracks[0];
            assert!(
                track
                    .clips
                    .iter()
                    .flat_map(|c| &c.effects)
                    .all(|e| catalog.look(e.fx.as_str(), e.version).is_none()),
                "{}",
                look.id
            );
            if look.on == On::Transition {
                assert_eq!(track.transitions[0].fx.as_str(), STACK, "{}", look.id);
            }
            let report = crate::validate(&expanded, catalog);
            assert!(
                report.iter().all(|d| d.severity != crate::Severity::Error),
                "{}: {report:?}",
                look.id
            );
        }
    }

    /// `look.zoom-through@2` brings the next shot in punched in, as far as the outgoing one went,
    /// and settles it on 1, so it fills the frame all the way through. `@1` grew it from under 1,
    /// whole from 30%: an inset with hard edges over the outgoing shot, which documents naming
    /// `@1` keep drawing.
    #[test]
    fn zoom_through_2_never_draws_the_next_shot_smaller_than_the_frame() {
        let rate = Rate::FPS_24;
        // The incoming clip's least scale through the transition and its scale after it, each
        // with any `scale_x` and `scale_y` on it.
        let incoming = |version: u32, strength: f64, align: crate::Align, frames: i64| {
            let solid = |id: &str, at: i64| {
                let solid = Content::Generator {
                    fx: Id::new("solid").unwrap(),
                    version: 1,
                    params: Params::new(),
                };
                Clip::new(
                    Id::new(id).unwrap(),
                    solid,
                    rate.time_of(at),
                    rate.time_of(48),
                )
            };
            let transition = crate::Transition {
                id: Id::new("t1").unwrap(),
                from: Id::new("c1").unwrap(),
                to: Id::new("c2").unwrap(),
                fx: Id::new("look.zoom-through").unwrap(),
                version,
                duration: rate.time_of(frames),
                align,
                params: [("strength".into(), Param::Static(Value::Number(strength)))].into(),
            };
            let (before, after) = transition.split_at_cut(rate);
            let mut track = crate::Track::new(Id::new("V1").unwrap(), crate::TrackKind::Video);
            track.clips = vec![solid("c1", 0), solid("c2", 48)];
            track.transitions.push(transition);
            let mut project = Project::new("p");
            project.sequences.push(crate::Sequence {
                buses: Vec::new(),
                id: Id::new("s1").unwrap(),
                name: "s1".into(),
                rate,
                drop_frame: false,
                width: 320,
                height: 180,
                sample_rate: 48_000,
                color: Default::default(),
                start: Time::ZERO,
                tracks: vec![track],
                markers: Vec::new(),
            });
            let expanded = expand(&project, Catalog::bundled()).unwrap();
            let clip = &expanded.sequences[0].tracks[0].clips[1];
            for moved in ["x", "y", "rotation"] {
                assert!(!clip.props.contains_key(moved), "{moved}");
            }
            let scale = |at: Time| {
                let at = at - clip.start;
                let value = |prop: &str| {
                    clip.props
                        .get(prop)
                        .map_or(1.0, |p| p.value_at(at).as_number().unwrap())
                };
                value("scale") * value("scale_x").min(value("scale_y"))
            };
            // Every eighth of a frame, from where it starts to past where it ends.
            let (cut, step) = (rate.time_of(48), rate.time_of(1).flicks() / 8);
            let least = (0..)
                .map(|n| cut - before + Time::from_flicks(n * step))
                .take_while(|&at| at <= cut + after)
                .map(scale)
                .fold(f64::INFINITY, f64::min);
            (least, scale(cut + after + rate.time_of(1)))
        };
        for strength in [0.0, 0.25, 1.0, 2.0] {
            for align in [crate::Align::Center, crate::Align::Start, crate::Align::End] {
                for frames in [3, 10, 31] {
                    let (least, after) = incoming(2, strength, align, frames);
                    assert!(least >= 1.0, "{strength} {align:?} {frames}f: {least}");
                    assert_eq!(after, 1.0, "{strength} {align:?} {frames}f");
                }
            }
        }
        let (least, after) = incoming(1, 1.0, crate::Align::Center, 10);
        assert_eq!((least, after), (0.7, 1.0));
    }

    /// The looks that turn the frame in depth put both clips in depth, turn them about the axis
    /// their direction names, and hand over where the turn is edge on: on the cut's own frame,
    /// however the turn's keys fall between frames, the outgoing clip is gone and the incoming one
    /// edge on, so neither shows.
    #[test]
    fn a_turn_in_depth_hands_over_edge_on_at_the_cut() {
        let rate = Rate::FPS_24;
        let solid = |id: &str, at: i64| {
            let solid = Content::Generator {
                fx: Id::new("solid").unwrap(),
                version: 1,
                params: Params::new(),
            };
            Clip::new(
                Id::new(id).unwrap(),
                solid,
                rate.time_of(at),
                rate.time_of(48),
            )
        };
        for look in ["look.flip-motion", "look.spin-3d", "look.spinback-3d"] {
            for direction in ["from-north", "from-east", "from-south", "from-west"] {
                for frames in [4, 10, 12, 30] {
                    let mut track =
                        crate::Track::new(Id::new("V1").unwrap(), crate::TrackKind::Video);
                    track.clips = vec![solid("c1", 0), solid("c2", 48)];
                    track.transitions.push(crate::Transition {
                        id: Id::new("t1").unwrap(),
                        from: Id::new("c1").unwrap(),
                        to: Id::new("c2").unwrap(),
                        fx: Id::new(look).unwrap(),
                        version: 1,
                        duration: rate.time_of(frames),
                        align: crate::Align::Center,
                        params: [(
                            "direction".into(),
                            Param::Static(Value::Enum(direction.into())),
                        )]
                        .into(),
                    });
                    let mut project = Project::new("p");
                    project.sequences.push(crate::Sequence {
                        buses: Vec::new(),
                        id: Id::new("s1").unwrap(),
                        name: "s1".into(),
                        rate,
                        drop_frame: false,
                        width: 320,
                        height: 180,
                        sample_rate: 48_000,
                        color: Default::default(),
                        start: Time::ZERO,
                        tracks: vec![track],
                        markers: Vec::new(),
                    });
                    let expanded = expand(&project, Catalog::bundled()).unwrap();
                    let clips = &expanded.sequences[0].tracks[0].clips;
                    let cut = rate.time_of(48);
                    let at = |clip: &Clip, prop: &str, time: Time| {
                        clip.props
                            .get(prop)
                            .map_or(0.0, |p| p.value_at(time - clip.start).as_number().unwrap())
                    };
                    let case = format!("{look} {direction} {frames}f");
                    for clip in clips {
                        assert_eq!(
                            clip.props.get("three_d"),
                            Some(&Param::Static(Value::Bool(true))),
                            "{case}"
                        );
                    }
                    // Flip and spin turn about the axis across the way the next shot comes from;
                    // spinback about the other.
                    let across = matches!(direction, "from-east" | "from-west");
                    let (turns, still) = if across == (look == "look.spinback-3d") {
                        ("rotate_x", "rotate_y")
                    } else {
                        ("rotate_y", "rotate_x")
                    };
                    let (a, b) = (&clips[0], &clips[1]);
                    let early = cut - rate.time_of(1);
                    assert!(at(a, turns, early).abs() > 1.0, "{case}");
                    assert_eq!(at(a, still, early), 0.0, "{case}");
                    assert_eq!(at(a, "opacity", cut), 0.0, "{case}");
                    assert_eq!(at(b, turns, cut).abs(), 90.0, "{case}");
                    assert_eq!(at(b, still, cut), 0.0, "{case}");
                }
            }
        }
    }

    /// A transition look changes the clips only across the transition: before it, the outgoing
    /// clip has every number and color the look sets as the clip's own; after it, the incoming one
    /// does, for every option of every choice.
    #[test]
    fn a_transition_look_leaves_the_clips_as_they_were_outside_it() {
        let catalog = Catalog::bundled();
        let rate = Rate::FPS_24;
        // A color of the clips' own, which no look sets.
        let mine = Value::Color(Rgba::parse("#102030").unwrap());
        let solid = |id: &str, at: i64| {
            let solid = Content::Generator {
                fx: Id::new("solid").unwrap(),
                version: 1,
                params: Params::new(),
            };
            let mut clip = Clip::new(
                Id::new(id).unwrap(),
                solid,
                rate.time_of(at),
                rate.time_of(48),
            );
            clip.props
                .insert("border_color".into(), Param::Static(mine.clone()));
            clip
        };
        for look in catalog.looks().filter(|look| look.on == On::Transition) {
            let mut choices = vec![Params::new()];
            for param in &look.params {
                if let ParamType::Enum(options) = &param.def.ty {
                    choices = options
                        .iter()
                        .map(|option| {
                            [(
                                param.def.name.clone(),
                                Param::Static(Value::Enum(option.clone())),
                            )]
                            .into()
                        })
                        .collect();
                }
            }
            for params in choices {
                let transition = crate::Transition {
                    id: Id::new("t1").unwrap(),
                    from: Id::new("c1").unwrap(),
                    to: Id::new("c2").unwrap(),
                    fx: look.id.clone(),
                    version: look.version,
                    duration: rate.time_of(12),
                    align: crate::Align::Center,
                    params: params.clone(),
                };
                let (before, after) = transition.split_at_cut(rate);
                let mut track = crate::Track::new(Id::new("V1").unwrap(), crate::TrackKind::Video);
                track.clips = vec![solid("c1", 0), solid("c2", 48)];
                track.transitions.push(transition);
                let mut project = Project::new("p");
                project.sequences.push(crate::Sequence {
                    buses: Vec::new(),
                    id: Id::new("s1").unwrap(),
                    name: "s1".into(),
                    rate,
                    drop_frame: false,
                    width: 320,
                    height: 180,
                    sample_rate: 48_000,
                    color: Default::default(),
                    start: Time::ZERO,
                    tracks: vec![track],
                    markers: Vec::new(),
                });
                let expanded = expand(&project, catalog).unwrap();
                let clips = &expanded.sequences[0].tracks[0].clips;
                let cut = rate.time_of(48);
                let one = rate.time_of(1);
                for (clip, time) in [
                    (&clips[0], cut - before - one),
                    (&clips[1], cut + after + one),
                ] {
                    for (prop, param) in &clip.props {
                        let value = param.value_at(time - clip.start);
                        match catalog.prop(Domain::Video, prop).unwrap().default.clone() {
                            Value::Number(own) => {
                                let value = value.as_number().unwrap();
                                assert!(
                                    (value - own).abs() < 1e-9,
                                    "{} {params:?} `{}` {prop}: {value}",
                                    look.id,
                                    clip.id
                                );
                            }
                            Value::Color(_) => assert_eq!(
                                value, mine,
                                "{} {params:?} `{}` {prop}",
                                look.id, clip.id
                            ),
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    /// A look's switch stands for the clip's, its choice picks one number for each option, and
    /// what cannot be either is refused where it is written.
    #[test]
    fn a_look_writes_a_switch_or_a_color_as_a_word_and_picks_a_number_for_each_option() {
        let look = |lines: &str| {
            read(
                &format!(
                    "kerf-look 1\nlook look.t version=1 on=transition\n  doc \"Turns.\"\n  param way choice options=left|right\n  param size number default=1\n  param card color default=#ff0000\n{lines}\n"
                ),
                "t",
            )
        };
        assert!(look("  a set three_d=true\n  a set rotate_y={0%:0 100%:$way[90,-90]}").is_ok());
        assert!(look("  a set border_color=$card\n  b set border_color=#00ff00").is_ok());
        for (line, error) in [
            ("  a set three_d=1", "`three_d` is true or false"),
            ("  a set x=true", "`x` is a number, not `true`"),
            (
                "  a set border_color=1",
                "`border_color` is a color, like #ffffff",
            ),
            (
                "  a set border_color=white",
                "`border_color` is a color, like #ffffff",
            ),
            (
                "  a set border_color=$size",
                "`border_color` cannot be `$size`, which is no color",
            ),
            (
                "  a set three_d=$card",
                "`three_d` cannot be `$card`, which is no switch",
            ),
            (
                "  a set border=$card",
                "`border` cannot be `$card`, which is no number",
            ),
            (
                "  a set rotate_y=$way[90]",
                "`$way` has 2 options, and picks from as many numbers, not 1",
            ),
            ("  a set rotate_y=$size[1,2]", "`$size` is not a choice"),
            ("  a set rotate_y=$side[1,2]", "unknown parameter `$side`"),
        ] {
            let message = look(line).map(|_| ()).unwrap_err().message;
            assert_eq!(message, error, "{line}");
        }
    }

    #[test]
    fn clip_look_composes_over_expression_driven_properties() {
        use crate::expr::Expression;
        let catalog = Catalog::bundled();
        let rate = Rate::FPS_24;
        let base_x = Expression::parse("sin(t*4)*0.2").unwrap();
        let solid = Content::Generator {
            fx: Id::new("solid").unwrap(),
            version: 1,
            params: Params::new(),
        };
        let mut clip = Clip::new(Id::new("c1").unwrap(), solid, Time::ZERO, rate.time_of(48));
        clip.props.insert("x".into(), Param::Expr(base_x.clone()));
        clip.effects.push(Effect {
            fx: Id::new("look.shake").unwrap(),
            version: 1,
            enabled: true,
            params: [
                ("intensity".into(), Param::Static(Value::Number(0.5))),
                ("hit".into(), Param::Static(Value::Number(0.5))),
            ]
            .into(),
        });
        let mut track = crate::Track::new(Id::new("V1").unwrap(), crate::TrackKind::Video);
        track.clips.push(clip.clone());
        let mut project = Project::new("p");
        project.sequences.push(crate::Sequence {
            buses: Vec::new(),
            id: Id::new("s1").unwrap(),
            name: "s1".into(),
            rate,
            drop_frame: false,
            width: 320,
            height: 180,
            sample_rate: 48_000,
            color: Default::default(),
            start: Time::ZERO,
            tracks: vec![track],
            markers: Vec::new(),
        });

        // Reference: same look applied over static x=0 gives pure shake offset.
        let mut ref_project = project.clone();
        ref_project.sequences[0].tracks[0].clips[0]
            .props
            .remove("x");
        let ref_expanded = expand(&ref_project, catalog).unwrap();
        let expanded = expand(&project, catalog).expect("look composes over Expr");
        let got_x = &expanded.sequences[0].tracks[0].clips[0].props["x"];
        let shake_x = &ref_expanded.sequences[0].tracks[0].clips[0].props["x"];
        assert!(matches!(got_x, Param::Expr(_)), "expected composed Expr");
        for f in [0, 6, 12, 14, 18, 30] {
            let t = rate.time_of(f);
            let actual = got_x.value_at(t).as_number().unwrap();
            let expected = base_x.value_at(t) + shake_x.value_at(t).as_number().unwrap();
            assert!(
                (actual - expected).abs() < 1e-6,
                "frame {f}: actual={actual} expected={expected}"
            );
        }
    }

    #[test]
    fn project_catalog_isolates_concurrent_projects_and_reclaims_memory() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;

        struct TempDirGuard(std::path::PathBuf);
        impl TempDirGuard {
            fn new(tag: &str) -> Self {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                let n = NEXT.fetch_add(1, Ordering::Relaxed);
                let dir = std::env::temp_dir().join(format!(
                    "kerf-model-project-catalog-{tag}-{}-{n}",
                    std::process::id()
                ));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                Self(dir)
            }
        }
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let only_a = "kerf-look 1\n\
            look look.iso.only_a version=1 name=\"Only A\" category=\"Test\" on=clip\n\
              doc \"Only project A\"\n\
              set x=0.11\n";
        let only_b = "kerf-look 1\n\
            look look.iso.only_b version=1 name=\"Only B\" category=\"Test\" on=clip\n\
              doc \"Only project B\"\n\
              set x=0.22\n";
        let shared_a = "kerf-look 1\n\
            look look.iso.shared version=1 name=\"Shared A\" category=\"Test\" on=clip\n\
              doc \"Shared definition A\"\n\
              set x=0.33\n";
        let shared_b = "kerf-look 1\n\
            look look.iso.shared version=1 name=\"Shared B\" category=\"Test\" on=clip\n\
              doc \"Shared definition B\"\n\
              set x=-0.44\n";

        let dir_a = TempDirGuard::new("a");
        let dir_b = TempDirGuard::new("b");
        let looks_a = project_looks(&dir_a.0);
        let looks_b = project_looks(&dir_b.0);
        std::fs::create_dir_all(&looks_a).unwrap();
        std::fs::create_dir_all(&looks_b).unwrap();
        std::fs::write(looks_a.join("only_a.kerflook"), only_a).unwrap();
        std::fs::write(looks_a.join("shared.kerflook"), shared_a).unwrap();
        std::fs::write(looks_b.join("only_b.kerflook"), only_b).unwrap();
        std::fs::write(looks_b.join("shared.kerflook"), shared_b).unwrap();

        let pc_a = ProjectCatalog::open(&dir_a.0).unwrap();
        let pc_b = ProjectCatalog::open(&dir_b.0).unwrap();

        // 1. Bundled catalog never receives project looks.
        assert!(Catalog::bundled().look("look.iso.only_a", 1).is_none());
        assert!(Catalog::bundled().look("look.iso.only_b", 1).is_none());
        assert!(Catalog::bundled().look("look.iso.shared", 1).is_none());

        // 2. Project A and Project B stay isolated, even on the same look id.
        let cat_a = pc_a.current();
        let cat_b = pc_b.current();
        assert!(cat_a.look("look.iso.only_a", 1).is_some());
        assert!(cat_a.look("look.iso.only_b", 1).is_none());
        assert!(cat_b.look("look.iso.only_b", 1).is_some());
        assert!(cat_b.look("look.iso.only_a", 1).is_none());
        assert_eq!(
            cat_a.fx("look.iso.shared").unwrap().doc,
            "Shared A: Shared definition A"
        );
        assert_eq!(
            cat_b.fx("look.iso.shared").unwrap().doc,
            "Shared B: Shared definition B"
        );

        // 3. Stamp fast-path returns refreshed=false; error preserves previous valid snapshot.
        let (same_a, refreshed) = pc_a.refresh().unwrap();
        assert!(!refreshed);
        assert!(Arc::ptr_eq(&cat_a, &same_a));

        let bad_file = looks_a.join("broken.kerflook");
        std::fs::write(&bad_file, "kerf-look 1\nnot valid syntax\n").unwrap();
        assert!(pc_a.refresh().is_err());
        assert!(Arc::ptr_eq(&pc_a.current(), &cat_a));
        assert!(pc_a.current().look("look.iso.only_a", 1).is_some());
        std::fs::remove_file(&bad_file).unwrap();

        // 4. Multi-threaded concurrent refreshes across both projects stay isolated.
        let added_a = "kerf-look 1\n\
            look look.iso.extra_a version=1 name=\"Extra A\" category=\"Test\" on=clip\n\
              doc \"Added later to A\"\n\
              set x=0.55\n";
        std::fs::write(looks_a.join("extra_a.kerflook"), added_a).unwrap();

        std::thread::scope(|scope| {
            for worker in 0..8 {
                let pc_a = pc_a.clone();
                let pc_b = pc_b.clone();
                scope.spawn(move || {
                    for _ in 0..16 {
                        let a = pc_a.refresh().unwrap().0;
                        let b = pc_b.refresh().unwrap().0;
                        assert!(a.look("look.iso.only_a", 1).is_some());
                        assert!(a.look("look.iso.extra_a", 1).is_some());
                        assert!(a.look("look.iso.only_b", 1).is_none());
                        assert!(b.look("look.iso.only_b", 1).is_some());
                        assert!(b.look("look.iso.only_a", 1).is_none());
                        assert!(b.look("look.iso.extra_a", 1).is_none());
                        if worker % 2 == 0 {
                            assert!(Catalog::bundled().look("look.iso.shared", 1).is_none());
                        }
                    }
                });
            }
        });

        // 5. Dropping ProjectCatalog and all Arc snapshots reclaims the Catalog (zero leak).
        let weak_a = Arc::downgrade(&pc_a.current());
        let weak_old_a = Arc::downgrade(&cat_a);
        drop(same_a);
        drop(cat_a);
        assert!(weak_old_a.upgrade().is_none());
        drop(pc_a);
        assert!(weak_a.upgrade().is_none());
        drop(cat_b);
        drop(pc_b);
    }
}
