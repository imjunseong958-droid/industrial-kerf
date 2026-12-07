//! Typed SSA graph IR for [`Num`] kernels with algebraic simplification, color-gauge
//! cancellation (`linear_to_srgb(srgb_to_linear(x)) → x`), hash-consed CSE, and dead-code
//! elimination before WGSL code generation.

use crate::Num;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::{Add, Div, Mul, Neg, Sub};

/// A symbolic SSA node handle implementing [`Num`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Sym(pub u32);

/// Statistics reported by [`Graph::emit_wgsl_body`] so tests and diagnostics can observe
/// algebraic/gauge reductions mechanically.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GraphStats {
    pub raw_ops: usize,
    pub folded_constants: usize,
    pub algebraic_rewrites: usize,
    pub gauge_cancellations: usize,
    pub cse_hits: usize,
    pub live_nodes: usize,
    pub egraph_rewrites: usize,
    pub egraph_nodes: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Op {
    Lit(f32),
    Input(String),
    Add(u32, u32),
    Sub(u32, u32),
    Mul(u32, u32),
    Div(u32, u32),
    Neg(u32),
    Min(u32, u32),
    Max(u32, u32),
    Sqrt(u32),
    Abs(u32),
    Hypot(u32, u32),
    PowConst(u32, f32),
    Pow(u32, u32),
    Exp(u32),
    Ln(u32),
    Log10(u32),
    Sin(u32),
    Cos(u32),
    Tan(u32),
    Atan2(u32, u32),
    Hash21(u32, u32),
    Floor(u32),
    Fract(u32),
    RemEuclid(u32, u32),
    LinearToSrgb(u32),
    LinearToSrgbExact(u32),
    SrgbToLinear(u32),
    Lut1D {
        x: u32,
        channel: u8,
        row: u16,
    },
    /// Bilinear clamped 2D image/AOV sample on slot `tex` (`0=src/a`, `1=aux/b`, `2=depth`,
    /// `3=normal`, `4=velocity`, `5=ids`) at normalized UV `(u, v)`, extracting `channel` in `0..4`.
    Sample2D {
        tex: u8,
        u: u32,
        v: u32,
        channel: u8,
    },
    SelectAtMost {
        lhs: u32,
        rhs: u32,
        yes: u32,
        no: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum OpKey {
    Lit(u32),
    Input(String),
    Add(u32, u32),
    Sub(u32, u32),
    Mul(u32, u32),
    Div(u32, u32),
    Neg(u32),
    Min(u32, u32),
    Max(u32, u32),
    Sqrt(u32),
    Abs(u32),
    Hypot(u32, u32),
    PowConst(u32, u32),
    Pow(u32, u32),
    Exp(u32),
    Ln(u32),
    Log10(u32),
    Sin(u32),
    Cos(u32),
    Tan(u32),
    Atan2(u32, u32),
    Hash21(u32, u32),
    Floor(u32),
    Fract(u32),
    RemEuclid(u32, u32),
    LinearToSrgb(u32),
    LinearToSrgbExact(u32),
    SrgbToLinear(u32),
    Lut1D(u32, u8, u16),
    Sample2D(u8, u32, u32, u8),
    SelectAtMost(u32, u32, u32, u32),
}

fn canon_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

fn op_key(op: &Op) -> OpKey {
    match op {
        Op::Lit(v) => OpKey::Lit(canon_bits(*v)),
        Op::Input(name) => OpKey::Input(name.clone()),
        Op::Add(a, b) => OpKey::Add(*a, *b),
        Op::Sub(a, b) => OpKey::Sub(*a, *b),
        Op::Mul(a, b) => OpKey::Mul(*a, *b),
        Op::Div(a, b) => OpKey::Div(*a, *b),
        Op::Neg(a) => OpKey::Neg(*a),
        Op::Min(a, b) => OpKey::Min(*a, *b),
        Op::Max(a, b) => OpKey::Max(*a, *b),
        Op::Sqrt(a) => OpKey::Sqrt(*a),
        Op::Abs(a) => OpKey::Abs(*a),
        Op::Hypot(a, b) => OpKey::Hypot(*a, *b),
        Op::PowConst(a, p) => OpKey::PowConst(*a, canon_bits(*p)),
        Op::Pow(a, b) => OpKey::Pow(*a, *b),
        Op::Exp(a) => OpKey::Exp(*a),
        Op::Ln(a) => OpKey::Ln(*a),
        Op::Log10(a) => OpKey::Log10(*a),
        Op::Sin(a) => OpKey::Sin(*a),
        Op::Cos(a) => OpKey::Cos(*a),
        Op::Tan(a) => OpKey::Tan(*a),
        Op::Atan2(a, b) => OpKey::Atan2(*a, *b),
        Op::Hash21(a, b) => OpKey::Hash21(*a, *b),
        Op::Floor(a) => OpKey::Floor(*a),
        Op::Fract(a) => OpKey::Fract(*a),
        Op::RemEuclid(a, b) => OpKey::RemEuclid(*a, *b),
        Op::LinearToSrgb(a) => OpKey::LinearToSrgb(*a),
        Op::LinearToSrgbExact(a) => OpKey::LinearToSrgbExact(*a),
        Op::SrgbToLinear(a) => OpKey::SrgbToLinear(*a),
        Op::Lut1D { x, channel, row } => OpKey::Lut1D(*x, *channel, *row),
        Op::Sample2D { tex, u, v, channel } => OpKey::Sample2D(*tex, *u, *v, *channel),
        Op::SelectAtMost { lhs, rhs, yes, no } => OpKey::SelectAtMost(*lhs, *rhs, *yes, *no),
    }
}

/// Format an `f32` literal safely for WGSL (always has a decimal point or exponent, never NaN/inf).
pub(crate) fn fmt_f32(v: f32) -> String {
    let v = if !v.is_finite() || v == 0.0 { 0.0 } else { v };
    let text = format!("{v:?}");
    if text.contains('.') || text.contains('e') || text.contains('E') {
        text
    } else {
        format!("{text}.0")
    }
}

/// SSA computation graph built by tracing generic [`Num`] functions over [`Sym`].
#[derive(Clone, Default)]
pub struct Graph {
    nodes: Vec<Op>,
    intern: HashMap<OpKey, u32>,
    stats: GraphStats,
}

thread_local! {
    static ACTIVE: RefCell<Graph> = RefCell::new(Graph::default());
}

impl Graph {
    /// Trace `body` into a fresh optimized SSA [`Graph`].
    pub fn trace<T>(body: impl FnOnce() -> T) -> (Self, T) {
        ACTIVE.with(|cell| *cell.borrow_mut() = Graph::default());
        let out = body();
        let graph = ACTIVE.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
        (graph, out)
    }

    /// Reference an external WGSL expression (e.g., `"c.x"` or `"u.p[0u].x"`).
    pub fn input(expr: impl Into<String>) -> Sym {
        ACTIVE.with(|cell| cell.borrow_mut().intern_node(Op::Input(expr.into())))
    }

    /// Sample 4 channels from 2D image/AOV slot `tex` (`0=src/a`, `1=aux/b`, `2=depth`, `3=normal`,
    /// `4=velocity`) at normalized UV `(u, v)`.
    pub fn sample_2d(tex: u8, u: Sym, v: Sym) -> [Sym; 4] {
        ACTIVE.with(|cell| {
            let mut graph = cell.borrow_mut();
            std::array::from_fn(|ch| graph.sample_2d_channel(tex, u.0, v.0, ch as u8))
        })
    }

    pub fn stats(&self) -> GraphStats {
        self.stats
    }

    pub(crate) fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub(crate) fn node(&self, idx: usize) -> &Op {
        &self.nodes[idx]
    }

    pub(crate) fn push_interned(&mut self, op: Op) -> Sym {
        self.intern_node(op)
    }

    pub(crate) fn inherit_stats(
        &mut self,
        prev: GraphStats,
        egraph_rewrites: usize,
        gauge_hits: usize,
        egraph_nodes: usize,
    ) {
        self.stats = prev;
        self.stats.egraph_rewrites += egraph_rewrites;
        self.stats.gauge_cancellations += gauge_hits;
        self.stats.egraph_nodes = egraph_nodes;
    }

    /// Run bounded E-Graph equality saturation over `roots`, returning an algebraically simplified
    /// equivalent [`Graph`] and remapped root handles.
    pub fn saturate_egraph(
        &self,
        roots: &[Sym],
        limits: crate::egraph::EGraphLimits,
    ) -> (Self, Vec<Sym>) {
        crate::egraph::saturate_ir_graph(self, roots, limits)
    }

    pub(crate) fn live_mask(&self, roots: &[Sym]) -> Vec<bool> {
        let mut live = vec![false; self.nodes.len()];
        let mut stack: Vec<u32> = roots.iter().map(|s| s.0).collect();
        while let Some(id) = stack.pop() {
            let idx = id as usize;
            if live[idx] {
                continue;
            }
            live[idx] = true;
            match &self.nodes[idx] {
                Op::Lit(_) | Op::Input(_) => {}
                Op::Neg(a)
                | Op::Sqrt(a)
                | Op::Abs(a)
                | Op::PowConst(a, _)
                | Op::Exp(a)
                | Op::Ln(a)
                | Op::Log10(a)
                | Op::Sin(a)
                | Op::Cos(a)
                | Op::Tan(a)
                | Op::Floor(a)
                | Op::Fract(a)
                | Op::LinearToSrgb(a)
                | Op::LinearToSrgbExact(a)
                | Op::SrgbToLinear(a)
                | Op::Lut1D { x: a, .. } => stack.push(*a),
                Op::Add(a, b)
                | Op::Sub(a, b)
                | Op::Mul(a, b)
                | Op::Div(a, b)
                | Op::Min(a, b)
                | Op::Max(a, b)
                | Op::Hypot(a, b)
                | Op::Pow(a, b)
                | Op::Atan2(a, b)
                | Op::RemEuclid(a, b)
                | Op::Hash21(a, b)
                | Op::Sample2D { u: a, v: b, .. } => {
                    stack.push(*a);
                    stack.push(*b);
                }
                Op::SelectAtMost { lhs, rhs, yes, no } => {
                    stack.push(*lhs);
                    stack.push(*rhs);
                    stack.push(*yes);
                    stack.push(*no);
                }
            }
        }
        live
    }

    fn as_lit(&self, id: u32) -> Option<f32> {
        match self.nodes[id as usize] {
            Op::Lit(v) => Some(v),
            _ => None,
        }
    }

    fn is_non_negative(&self, id: u32) -> bool {
        match &self.nodes[id as usize] {
            Op::Lit(v) => *v >= 0.0,
            Op::Abs(_)
            | Op::Sqrt(_)
            | Op::Hypot(_, _)
            | Op::Exp(_)
            | Op::Fract(_)
            | Op::Hash21(_, _) => true,
            Op::Max(a, b) => self.is_non_negative(*a) || self.is_non_negative(*b),
            Op::Min(a, b) => self.is_non_negative(*a) && self.is_non_negative(*b),
            Op::Add(a, b) | Op::Mul(a, b) | Op::Div(a, b) => {
                self.is_non_negative(*a) && self.is_non_negative(*b)
            }
            Op::PowConst(a, p) => self.is_non_negative(*a) || *p == 2.0,
            Op::Pow(a, _) => self.is_non_negative(*a),
            Op::LinearToSrgb(a) | Op::LinearToSrgbExact(a) | Op::SrgbToLinear(a) => {
                self.is_non_negative(*a)
            }
            Op::Lut1D { .. } => true,
            Op::SelectAtMost { yes, no, .. } => {
                self.is_non_negative(*yes) && self.is_non_negative(*no)
            }
            _ => false,
        }
    }

    fn is_at_most_one(&self, id: u32) -> bool {
        match &self.nodes[id as usize] {
            Op::Lit(v) => *v <= 1.0,
            Op::Min(a, b) => self.is_at_most_one(*a) || self.is_at_most_one(*b),
            Op::Max(a, b) => self.is_at_most_one(*a) && self.is_at_most_one(*b),
            Op::Mul(a, b) => {
                self.is_non_negative(*a)
                    && self.is_at_most_one(*a)
                    && self.is_non_negative(*b)
                    && self.is_at_most_one(*b)
            }
            Op::PowConst(a, p) => *p >= 0.0 && self.is_non_negative(*a) && self.is_at_most_one(*a),
            Op::Pow(a, b) => {
                self.is_non_negative(*a) && self.is_at_most_one(*a) && self.is_non_negative(*b)
            }
            Op::LinearToSrgb(a) | Op::LinearToSrgbExact(a) | Op::SrgbToLinear(a) => {
                self.is_at_most_one(*a)
            }
            Op::Lut1D { .. } => true,
            Op::SelectAtMost { yes, no, .. } => {
                self.is_at_most_one(*yes) && self.is_at_most_one(*no)
            }
            _ => false,
        }
    }

    fn intern_node(&mut self, op: Op) -> Sym {
        let key = op_key(&op);
        if let Some(&existing) = self.intern.get(&key) {
            if !matches!(op, Op::Lit(_) | Op::Input(_)) {
                self.stats.cse_hits += 1;
            }
            return Sym(existing);
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(op);
        self.intern.insert(key, id);
        Sym(id)
    }

    fn lit(&mut self, value: f32) -> Sym {
        self.intern_node(Op::Lit(if value == 0.0 { 0.0 } else { value }))
    }

    fn add(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let (Some(x), Some(y)) = (self.as_lit(a), self.as_lit(b)) {
            let v = x + y;
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        if self.as_lit(a) == Some(0.0) {
            self.stats.algebraic_rewrites += 1;
            return Sym(b);
        }
        if self.as_lit(b) == Some(0.0) {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        if matches!(self.nodes[a as usize], Op::Neg(x) if x == b)
            || matches!(self.nodes[b as usize], Op::Neg(x) if x == a)
        {
            self.stats.algebraic_rewrites += 1;
            return self.lit(0.0);
        }
        // Reassociate `(x + c1) + c2 -> x + (c1 + c2)`.
        if let Some(c2) = self.as_lit(b)
            && let Op::Add(l, r) = self.nodes[a as usize]
        {
            if let Some(c1) = self.as_lit(r)
                && (c1 + c2).is_finite()
            {
                self.stats.algebraic_rewrites += 1;
                let c = self.lit(c1 + c2).0;
                return self.add(l, c);
            }
            if let Some(c1) = self.as_lit(l)
                && (c1 + c2).is_finite()
            {
                self.stats.algebraic_rewrites += 1;
                let c = self.lit(c1 + c2).0;
                return self.add(r, c);
            }
        }
        if let Some(c1) = self.as_lit(a)
            && let Op::Add(l, r) = self.nodes[b as usize]
        {
            if let Some(c2) = self.as_lit(r)
                && (c1 + c2).is_finite()
            {
                self.stats.algebraic_rewrites += 1;
                let c = self.lit(c1 + c2).0;
                return self.add(l, c);
            }
            if let Some(c2) = self.as_lit(l)
                && (c1 + c2).is_finite()
            {
                self.stats.algebraic_rewrites += 1;
                let c = self.lit(c1 + c2).0;
                return self.add(r, c);
            }
        }
        let (x, y) = if a <= b { (a, b) } else { (b, a) };
        self.intern_node(Op::Add(x, y))
    }

    fn sub(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let (Some(x), Some(y)) = (self.as_lit(a), self.as_lit(b)) {
            let v = x - y;
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        if a == b {
            self.stats.algebraic_rewrites += 1;
            return self.lit(0.0);
        }
        if self.as_lit(b) == Some(0.0) {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        if self.as_lit(a) == Some(0.0) {
            self.stats.algebraic_rewrites += 1;
            return self.neg(b);
        }
        self.intern_node(Op::Sub(a, b))
    }

    fn mul(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let (Some(x), Some(y)) = (self.as_lit(a), self.as_lit(b)) {
            let v = x * y;
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        if self.as_lit(a) == Some(0.0) || self.as_lit(b) == Some(0.0) {
            self.stats.algebraic_rewrites += 1;
            return self.lit(0.0);
        }
        if self.as_lit(a) == Some(1.0) {
            self.stats.algebraic_rewrites += 1;
            return Sym(b);
        }
        if self.as_lit(b) == Some(1.0) {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        // Cancel `(x / c) * c -> x` for non-zero constant `c`.
        if let Some(c) = self.as_lit(b)
            && c != 0.0
            && let Op::Div(num, den) = self.nodes[a as usize]
            && self.as_lit(den) == Some(c)
        {
            self.stats.algebraic_rewrites += 1;
            return Sym(num);
        }
        if let Some(c) = self.as_lit(a)
            && c != 0.0
            && let Op::Div(num, den) = self.nodes[b as usize]
            && self.as_lit(den) == Some(c)
        {
            self.stats.algebraic_rewrites += 1;
            return Sym(num);
        }
        // Reassociate `(x * c1) * c2 -> x * (c1 * c2)`.
        if let Some(c2) = self.as_lit(b)
            && let Op::Mul(l, r) = self.nodes[a as usize]
        {
            if let Some(c1) = self.as_lit(r)
                && (c1 * c2).is_finite()
            {
                self.stats.algebraic_rewrites += 1;
                let c = self.lit(c1 * c2).0;
                return self.mul(l, c);
            }
            if let Some(c1) = self.as_lit(l)
                && (c1 * c2).is_finite()
            {
                self.stats.algebraic_rewrites += 1;
                let c = self.lit(c1 * c2).0;
                return self.mul(r, c);
            }
        }
        if let Some(c1) = self.as_lit(a)
            && let Op::Mul(l, r) = self.nodes[b as usize]
        {
            if let Some(c2) = self.as_lit(r)
                && (c1 * c2).is_finite()
            {
                self.stats.algebraic_rewrites += 1;
                let c = self.lit(c1 * c2).0;
                return self.mul(l, c);
            }
            if let Some(c2) = self.as_lit(l)
                && (c1 * c2).is_finite()
            {
                self.stats.algebraic_rewrites += 1;
                let c = self.lit(c1 * c2).0;
                return self.mul(r, c);
            }
        }
        let (x, y) = if a <= b { (a, b) } else { (b, a) };
        self.intern_node(Op::Mul(x, y))
    }

    fn div(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if self.as_lit(b) == Some(0.0) {
            self.stats.folded_constants += 1;
            return self.lit(0.0);
        }
        if let (Some(x), Some(y)) = (self.as_lit(a), self.as_lit(b))
            && y != 0.0
        {
            let v = x / y;
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        if self.as_lit(b) == Some(1.0) {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        if self.as_lit(a) == Some(0.0)
            && let Some(y) = self.as_lit(b)
            && y != 0.0
        {
            self.stats.algebraic_rewrites += 1;
            return self.lit(0.0);
        }
        // Cancel `(x * c) / c -> x` for non-zero constant `c`.
        if let Some(c) = self.as_lit(b)
            && c != 0.0
            && let Op::Mul(l, r) = self.nodes[a as usize]
        {
            if self.as_lit(r) == Some(c) {
                self.stats.algebraic_rewrites += 1;
                return Sym(l);
            }
            if self.as_lit(l) == Some(c) {
                self.stats.algebraic_rewrites += 1;
                return Sym(r);
            }
        }
        self.intern_node(Op::Div(a, b))
    }

    fn neg(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            self.stats.folded_constants += 1;
            return self.lit(-x);
        }
        if let Op::Neg(inner) = self.nodes[a as usize] {
            self.stats.algebraic_rewrites += 1;
            return Sym(inner);
        }
        self.intern_node(Op::Neg(a))
    }

    fn min(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let (Some(x), Some(y)) = (self.as_lit(a), self.as_lit(b)) {
            self.stats.folded_constants += 1;
            return self.lit(x.min(y));
        }
        if a == b {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        if self.as_lit(b) == Some(1.0) && self.is_at_most_one(a) {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        if self.as_lit(a) == Some(1.0) && self.is_at_most_one(b) {
            self.stats.algebraic_rewrites += 1;
            return Sym(b);
        }
        let (x, y) = if a <= b { (a, b) } else { (b, a) };
        self.intern_node(Op::Min(x, y))
    }

    fn max(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let (Some(x), Some(y)) = (self.as_lit(a), self.as_lit(b)) {
            self.stats.folded_constants += 1;
            return self.lit(x.max(y));
        }
        if a == b {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        if self.as_lit(b) == Some(0.0) && self.is_non_negative(a) {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        if self.as_lit(a) == Some(0.0) && self.is_non_negative(b) {
            self.stats.algebraic_rewrites += 1;
            return Sym(b);
        }
        let (x, y) = if a <= b { (a, b) } else { (b, a) };
        self.intern_node(Op::Max(x, y))
    }

    fn sqrt(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a)
            && x >= 0.0
        {
            self.stats.folded_constants += 1;
            return self.lit(x.sqrt());
        }
        self.intern_node(Op::Sqrt(a))
    }

    fn abs(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            self.stats.folded_constants += 1;
            return self.lit(x.abs());
        }
        if self.is_non_negative(a) {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        self.intern_node(Op::Abs(a))
    }

    fn hypot(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let (Some(x), Some(y)) = (self.as_lit(a), self.as_lit(b)) {
            let v = x.hypot(y);
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        let (x, y) = if a <= b { (a, b) } else { (b, a) };
        self.intern_node(Op::Hypot(x, y))
    }

    fn pow_const(&mut self, a: u32, p: f32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            let v = x.powf(p);
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        if p == 0.0 {
            self.stats.algebraic_rewrites += 1;
            return self.lit(1.0);
        }
        if p == 1.0 {
            self.stats.algebraic_rewrites += 1;
            return Sym(a);
        }
        if p == 2.0 {
            self.stats.algebraic_rewrites += 1;
            return self.mul(a, a);
        }
        // Compose nested constant powers `(x^q)^p -> x^(q*p)` for `x >= 0`.
        if let Op::PowConst(inner, q) = self.nodes[a as usize]
            && self.is_non_negative(inner)
        {
            let combined = q * p;
            if combined.is_finite() {
                self.stats.algebraic_rewrites += 1;
                if (combined - 1.0).abs() < 1e-6 {
                    return Sym(inner);
                }
                return self.pow_const(inner, combined);
            }
        }
        self.intern_node(Op::PowConst(a, p))
    }

    fn pow(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(p) = self.as_lit(b) {
            return self.pow_const(a, p);
        }
        self.intern_node(Op::Pow(a, b))
    }

    fn exp(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            let v = x.exp();
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        self.intern_node(Op::Exp(a))
    }

    fn ln(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a)
            && x > 0.0
        {
            let v = x.ln();
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        self.intern_node(Op::Ln(a))
    }

    fn log10(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a)
            && x > 0.0
        {
            let v = x.log10();
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        self.intern_node(Op::Log10(a))
    }

    fn sin(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            self.stats.folded_constants += 1;
            return self.lit(x.sin());
        }
        self.intern_node(Op::Sin(a))
    }

    fn cos(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            self.stats.folded_constants += 1;
            return self.lit(x.cos());
        }
        self.intern_node(Op::Cos(a))
    }

    fn tan(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            let v = x.tan();
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        self.intern_node(Op::Tan(a))
    }

    fn atan2(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let (Some(y), Some(x)) = (self.as_lit(a), self.as_lit(b)) {
            self.stats.folded_constants += 1;
            return self.lit(y.atan2(x));
        }
        self.intern_node(Op::Atan2(a, b))
    }

    fn floor(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            self.stats.folded_constants += 1;
            return self.lit(x.floor());
        }
        self.intern_node(Op::Floor(a))
    }

    fn fract(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            self.stats.folded_constants += 1;
            return self.lit(x - x.floor());
        }
        self.intern_node(Op::Fract(a))
    }

    fn rem_euclid(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if self.as_lit(b) == Some(0.0) {
            self.stats.folded_constants += 1;
            return self.lit(0.0);
        }
        if let (Some(x), Some(y)) = (self.as_lit(a), self.as_lit(b))
            && y > 0.0
        {
            let v = x.rem_euclid(y);
            if v.is_finite() {
                self.stats.folded_constants += 1;
                return self.lit(v);
            }
        }
        self.intern_node(Op::RemEuclid(a, b))
    }

    fn hash21(&mut self, a: u32, b: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let (Some(x), Some(y)) = (self.as_lit(a), self.as_lit(b)) {
            self.stats.folded_constants += 1;
            return self.lit(crate::hash21_bits(x, y));
        }
        self.intern_node(Op::Hash21(a, b))
    }

    fn linear_to_srgb(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            self.stats.folded_constants += 1;
            return self.lit(x.linear_to_srgb());
        }
        // Color-gauge cancellation: linear_to_srgb(srgb_to_linear(x)) == x for x >= 0.
        if let Op::SrgbToLinear(inner) = self.nodes[a as usize]
            && self.is_non_negative(inner)
        {
            self.stats.gauge_cancellations += 1;
            return Sym(inner);
        }
        self.intern_node(Op::LinearToSrgb(a))
    }

    fn linear_to_srgb_exact(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            self.stats.folded_constants += 1;
            return self.lit(x.linear_to_srgb());
        }
        self.intern_node(Op::LinearToSrgbExact(a))
    }

    fn srgb_to_linear(&mut self, a: u32) -> Sym {
        self.stats.raw_ops += 1;
        if let Some(x) = self.as_lit(a) {
            self.stats.folded_constants += 1;
            return self.lit(x.srgb_to_linear());
        }
        // Color-gauge cancellation: srgb_to_linear(linear_to_srgb(x)) == x for x >= 0.
        if let Op::LinearToSrgb(inner) = self.nodes[a as usize]
            && self.is_non_negative(inner)
        {
            self.stats.gauge_cancellations += 1;
            return Sym(inner);
        }
        self.intern_node(Op::SrgbToLinear(a))
    }

    fn lut1d(&mut self, x: u32, channel: u8, row: u16) -> Sym {
        self.stats.raw_ops += 1;
        self.intern_node(Op::Lut1D { x, channel, row })
    }

    fn sample_2d_channel(&mut self, tex: u8, u: u32, v: u32, channel: u8) -> Sym {
        self.stats.raw_ops += 1;
        self.intern_node(Op::Sample2D { tex, u, v, channel })
    }

    fn select_at_most(&mut self, lhs: u32, rhs: u32, yes: u32, no: u32) -> Sym {
        self.stats.raw_ops += 1;
        if yes == no {
            self.stats.algebraic_rewrites += 1;
            return Sym(yes);
        }
        if lhs == rhs {
            self.stats.algebraic_rewrites += 1;
            return Sym(yes);
        }
        if self.as_lit(lhs) == Some(0.0) && self.is_non_negative(rhs) {
            self.stats.algebraic_rewrites += 1;
            return Sym(yes);
        }
        if let (Some(l), Some(r)) = (self.as_lit(lhs), self.as_lit(rhs)) {
            self.stats.folded_constants += 1;
            return Sym(if l <= r { yes } else { no });
        }
        self.intern_node(Op::SelectAtMost { lhs, rhs, yes, no })
    }

    /// Evaluate the SSA graph generically over any [`Num`] (`f32` for CPU execution, `Dual` for
    /// exact forward-mode AD), given callbacks for named inputs and 2D texture/AOV sampling.
    pub fn eval_generic<N: Num>(
        &self,
        roots: &[Sym],
        input: impl Fn(&str) -> N,
        sample: impl Fn(u8, N, N) -> [N; 4],
    ) -> Vec<N> {
        let live = self.live_mask(roots);
        let mut vals = vec![N::lit(0.0); self.nodes.len()];
        let mut sample_cache: HashMap<(u8, u32, u32), [N; 4]> = HashMap::new();
        for (idx, op) in self.nodes.iter().enumerate() {
            if !live[idx] {
                continue;
            }
            vals[idx] = match op {
                Op::Lit(v) => N::lit(*v),
                Op::Input(name) => input(name),
                Op::Add(a, b) => vals[*a as usize] + vals[*b as usize],
                Op::Sub(a, b) => vals[*a as usize] - vals[*b as usize],
                Op::Mul(a, b) => vals[*a as usize] * vals[*b as usize],
                Op::Div(a, b) => vals[*a as usize] / vals[*b as usize],
                Op::Neg(a) => -vals[*a as usize],
                Op::Min(a, b) => vals[*a as usize].min(vals[*b as usize]),
                Op::Max(a, b) => vals[*a as usize].max(vals[*b as usize]),
                Op::Sqrt(a) => vals[*a as usize].sqrt(),
                Op::Abs(a) => vals[*a as usize].abs(),
                Op::Hypot(a, b) => vals[*a as usize].hypot(vals[*b as usize]),
                Op::PowConst(a, p) => vals[*a as usize].pow(*p),
                Op::Pow(a, b) => vals[*a as usize].powf(vals[*b as usize]),
                Op::Exp(a) => vals[*a as usize].exp(),
                Op::Ln(a) => vals[*a as usize].ln(),
                Op::Log10(a) => vals[*a as usize].log10(),
                Op::Sin(a) => vals[*a as usize].sin(),
                Op::Cos(a) => vals[*a as usize].cos(),
                Op::Tan(a) => vals[*a as usize].tan(),
                Op::Atan2(a, b) => vals[*a as usize].atan2(vals[*b as usize]),
                Op::Floor(a) => vals[*a as usize].floor(),
                Op::Fract(a) => vals[*a as usize].fract(),
                Op::RemEuclid(a, b) => vals[*a as usize].rem_euclid(vals[*b as usize]),
                Op::Hash21(a, b) => vals[*a as usize].hash21(vals[*b as usize]),
                Op::LinearToSrgb(a) => vals[*a as usize].linear_to_srgb(),
                Op::LinearToSrgbExact(a) => vals[*a as usize].linear_to_srgb_exact(),
                Op::SrgbToLinear(a) => vals[*a as usize].srgb_to_linear(),
                Op::Lut1D { x, channel, row } => {
                    vals[*x as usize].sample_lut1d(None, *channel as usize, *row)
                }
                Op::Sample2D { tex, u, v, channel } => {
                    let key = (*tex, *u, *v);
                    let px = *sample_cache
                        .entry(key)
                        .or_insert_with(|| sample(*tex, vals[*u as usize], vals[*v as usize]));
                    px[(*channel as usize).min(3)]
                }
                Op::SelectAtMost { lhs, rhs, yes, no } => {
                    let [out] = vals[*lhs as usize].if_at_most(
                        vals[*rhs as usize],
                        || [vals[*yes as usize]],
                        || [vals[*no as usize]],
                    );
                    out
                }
            };
        }
        roots.iter().map(|s| vals[s.0 as usize]).collect()
    }

    /// Emit dead-code-eliminated WGSL statements computing `roots`, returning `(body, root_exprs, stats)`.
    /// Expects `kpow`, `lin_to_srgb`, and `srgb_to_lin` helpers in scope (plus `sample_lut1d_{r,g,b}`
    /// when any `ToneLut1D` op is present, and `sample_2d_{src,aux,depth,normal,velocity}` when
    /// `Sample2D` ops are present).
    pub fn emit_wgsl_body(&self, roots: &[Sym], indent: &str) -> (String, Vec<String>, GraphStats) {
        let live = self.live_mask(roots);

        let atom = |id: u32| -> String {
            match &self.nodes[id as usize] {
                Op::Lit(v) => fmt_f32(*v),
                Op::Input(name) => name.clone(),
                _ => format!("s{id}"),
            }
        };

        let mut body = String::new();
        let mut live_nodes = 0usize;
        let mut sample_vars: HashMap<(u8, u32, u32), String> = HashMap::new();
        for (idx, op) in self.nodes.iter().enumerate() {
            if !live[idx] {
                continue;
            }
            let expr = match op {
                Op::Lit(_) | Op::Input(_) => continue,
                Op::Add(a, b) => format!("{} + {}", atom(*a), atom(*b)),
                Op::Sub(a, b) => format!("{} - {}", atom(*a), atom(*b)),
                Op::Mul(a, b) => format!("{} * {}", atom(*a), atom(*b)),
                Op::Div(a, b) => format!("{} / {}", atom(*a), atom(*b)),
                Op::Neg(a) => format!("-({})", atom(*a)),
                Op::Min(a, b) => format!("min({}, {})", atom(*a), atom(*b)),
                Op::Max(a, b) => format!("max({}, {})", atom(*a), atom(*b)),
                Op::Sqrt(a) => format!("sqrt({})", atom(*a)),
                Op::Abs(a) => format!("abs({})", atom(*a)),
                Op::Hypot(a, b) => format!("length(vec2({}, {}))", atom(*a), atom(*b)),
                Op::PowConst(a, p) => format!("kpow({}, {})", atom(*a), fmt_f32(*p)),
                Op::Pow(a, b) => format!("kpow({}, {})", atom(*a), atom(*b)),
                Op::Exp(a) => format!("exp({})", atom(*a)),
                Op::Ln(a) => format!("log({})", atom(*a)),
                Op::Log10(a) => {
                    format!(
                        "log2({}) * {}",
                        atom(*a),
                        fmt_f32(std::f32::consts::LOG10_2)
                    )
                }
                Op::Sin(a) => format!("sin({})", atom(*a)),
                Op::Cos(a) => format!("cos({})", atom(*a)),
                Op::Tan(a) => format!("tan({})", atom(*a)),
                Op::Atan2(a, b) => format!("atan2({}, {})", atom(*a), atom(*b)),
                Op::Floor(a) => format!("floor({})", atom(*a)),
                Op::Fract(a) => format!("fract({})", atom(*a)),
                Op::RemEuclid(a, b) => {
                    let (sa, sb) = (atom(*a), atom(*b));
                    format!("{sa} - {sb} * floor({sa} / {sb})")
                }
                Op::Hash21(a, b) => format!("khash21({}, {})", atom(*a), atom(*b)),
                Op::LinearToSrgb(a) | Op::LinearToSrgbExact(a) => {
                    format!("lin_to_srgb({})", atom(*a))
                }
                Op::SrgbToLinear(a) => format!("srgb_to_lin({})", atom(*a)),
                Op::Lut1D { x, channel, row } => {
                    let suffix = match channel {
                        0 => "r",
                        1 => "g",
                        _ => "b",
                    };
                    format!("sample_lut1d_{suffix}({}, {row})", atom(*x))
                }
                Op::Sample2D { tex, u, v, channel } => {
                    let key = (*tex, *u, *v);
                    let tex_var = if let Some(existing) = sample_vars.get(&key) {
                        existing.clone()
                    } else {
                        let name = format!("t{}", sample_vars.len());
                        let helper = match tex {
                            0 => "sample_2d_src",
                            1 => "sample_2d_aux",
                            2 => "sample_2d_depth",
                            3 => "sample_2d_normal",
                            4 => "sample_2d_velocity",
                            _ => "sample_2d_ids",
                        };
                        body.push_str(indent);
                        body.push_str(&format!(
                            "let {name}: vec4<f32> = {helper}({}, {});\n",
                            atom(*u),
                            atom(*v)
                        ));
                        sample_vars.insert(key, name.clone());
                        name
                    };
                    let comp = match channel {
                        0 => "x",
                        1 => "y",
                        2 => "z",
                        _ => "w",
                    };
                    format!("{tex_var}.{comp}")
                }
                Op::SelectAtMost { lhs, rhs, yes, no } => format!(
                    "select({}, {}, {} <= {})",
                    atom(*no),
                    atom(*yes),
                    atom(*lhs),
                    atom(*rhs)
                ),
            };
            live_nodes += 1;
            body.push_str(indent);
            body.push_str(&format!("let s{idx}: f32 = {expr};\n"));
        }
        let root_exprs = roots.iter().map(|s| atom(s.0)).collect();
        let mut stats = self.stats;
        stats.live_nodes = live_nodes;
        (body, root_exprs, stats)
    }
}

impl Add for Sym {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().add(self.0, rhs.0))
    }
}

impl Sub for Sym {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().sub(self.0, rhs.0))
    }
}

impl Mul for Sym {
    type Output = Self;
    fn mul(self, rhs: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().mul(self.0, rhs.0))
    }
}

impl Div for Sym {
    type Output = Self;
    fn div(self, rhs: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().div(self.0, rhs.0))
    }
}

impl Neg for Sym {
    type Output = Self;
    fn neg(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().neg(self.0))
    }
}

impl Num for Sym {
    fn lit(value: f32) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().lit(value))
    }
    fn min(self, other: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().min(self.0, other.0))
    }
    fn max(self, other: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().max(self.0, other.0))
    }
    fn sqrt(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().sqrt(self.0))
    }
    fn abs(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().abs(self.0))
    }
    fn hypot(self, other: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().hypot(self.0, other.0))
    }
    fn pow(self, power: f32) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().pow_const(self.0, power))
    }
    fn powf(self, power: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().pow(self.0, power.0))
    }
    fn exp(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().exp(self.0))
    }
    fn ln(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().ln(self.0))
    }
    fn log10(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().log10(self.0))
    }
    fn sin(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().sin(self.0))
    }
    fn cos(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().cos(self.0))
    }
    fn tan(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().tan(self.0))
    }
    fn atan2(self, x: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().atan2(self.0, x.0))
    }
    fn floor(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().floor(self.0))
    }
    fn fract(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().fract(self.0))
    }
    fn rem_euclid(self, by: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().rem_euclid(self.0, by.0))
    }
    fn hash21(self, y: Self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().hash21(self.0, y.0))
    }
    fn linear_to_srgb(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().linear_to_srgb(self.0))
    }
    fn linear_to_srgb_exact(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().linear_to_srgb_exact(self.0))
    }
    fn srgb_to_linear(self) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().srgb_to_linear(self.0))
    }
    fn if_at_most<const N: usize>(
        self,
        limit: Self,
        yes: impl FnOnce() -> [Self; N],
        no: impl FnOnce() -> [Self; N],
    ) -> [Self; N] {
        let (yes, no) = (yes(), no());
        ACTIVE.with(|cell| {
            let mut graph = cell.borrow_mut();
            std::array::from_fn(|at| graph.select_at_most(self.0, limit.0, yes[at].0, no[at].0))
        })
    }
    fn sample_lut1d(
        self,
        _lut: Option<&crate::egraph::ToneLut1D>,
        channel: usize,
        row: u16,
    ) -> Self {
        ACTIVE.with(|cell| cell.borrow_mut().lut1d(self.0, channel as u8, row))
    }
}
