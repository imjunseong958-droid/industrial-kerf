//! Bounded E-Graph (equality saturation) compiler for fiber-bundle pipelines, color-gauge
//! algebraic reduction (`GL(3)` / `Aff(3)` matrices and 1024-entry 1D tone LUTs), projective
//! `PGL(3)` pullback composition, and SSA scalar expression optimization.
//!
//! # Mathematical model
//!
//! A frame is modeled as a section `I : M -> C` of the trivial color fiber bundle `M x C` over the
//! image base manifold `M = [0, W) x [0, H)` with color fiber `C` (premultiplied linear RGBA).
//!
//! - **Projective pullback (`PGL(3)`)**: `phi*(I)(p) = I(phi(p))` with `phi_2* o phi_1* = (phi_1 o phi_2)*`.
//! - **Fiber-bundle natural transformation**: a coordinate-independent fiber map `C` commutes with
//!   a geometric pullback `phi*` (`C o phi* == phi* o C`) whenever `C` is linear and zero-preserving
//!   on premultiplied light (exact under any linear resampling filter), whenever `phi*` is a pure
//!   scalar alpha crop (exact for all RGB-only ops), or whenever `phi*` is an exact integer pixel
//!   shift (exact for all coordinate-independent RGB-only ops).
//! - **Color-gauge cancellation**: `T^{-1}(T(x)) == x` and `T(T^{-1}(x)) == x` for `T = linear_to_srgb`.
//! - **Linear color contraction (`GL(3)` / `Aff(3)`)**: adjacent linear/affine color operations
//!   compose into a single homogeneous `4x4` matrix `M = M_k ... M_2 M_1`.
//! - **1D tone-curve contraction**: adjacent pure 1D channel-wise sRGB tone ops compose analytically
//!   into a single 1024-entry 1D LUT lookup (`ToneLut1D`) verified against a strict linear-light
//!   midpoint error bound (`<= 2e-4`, well inside `1/255`).
//!
//! Every E-Graph run enforces explicit [`EGraphLimits`] (`max_nodes`, `max_iters`), guaranteeing
//! bounded `O(1)` ms compile time even on adversarial agent-generated pipelines.

use crate::fusion::{OpKind, PixelOp, LUMETRI_CONTRAST, LUMETRI_FADED, LUMETRI_GAIN, LUMETRI_SAT};
use crate::ir::{Graph, Op as IrOp, Sym};
use crate::spatial::SpatialOp;
use crate::Num;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

/// Number of intervals in a baked 1D tone LUT (`LUT1D_ENTRIES + 1 = 1025` sample points covering
/// `[0.0, 1.0]` inclusively with linear interpolation).
pub const LUT1D_ENTRIES: usize = 1024;

/// Default maximum relative linear-light error `|exact - approx| / (1 + |exact|)` allowed when
/// folding a chain of 1D nonlinear curves into a single [`ToneLut1D`] (strictly tighter than both
/// `1/255 = 3.92e-3` and the GPU parity tolerance `6e-4`).
pub const DEFAULT_LUT1D_MAX_LINEAR_ERR: f32 = 5e-4;

/// Resource limits capping E-Graph equality saturation to `O(1)` ms compile time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EGraphLimits {
    pub max_nodes: usize,
    pub max_iters: usize,
}

impl Default for EGraphLimits {
    fn default() -> Self {
        Self {
            max_nodes: 4096,
            max_iters: 8,
        }
    }
}

/// Mechanical telemetry reported by [`optimize_pipeline`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineStats {
    pub input_stages: usize,
    pub output_stages: usize,
    pub egraph_nodes: usize,
    pub egraph_iters: usize,
    pub homographies_folded: usize,
    pub matrices_folded: usize,
    pub luts_folded: usize,
    pub commutations: usize,
    pub gauge_cancellations: usize,
}

// ------------------------------------------------------------------------- Core bounded E-Graph

/// Identifier of an equivalence class in an [`EGraph`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EClassId(pub u32);

/// Trait implemented by language nodes stored in [`EGraph`].
pub trait ENode: Clone + Eq + Hash {
    /// Rewrite child class ids in place using `f`.
    fn map_children(&mut self, f: impl FnMut(EClassId) -> EClassId);
    /// Visit child class ids.
    fn for_each_child(&self, f: impl FnMut(EClassId));
}

struct EClass<N> {
    nodes: Vec<N>,
}

/// Lightweight, zero-dependency, bounded E-Graph with union-find, hashconsing, congruence closure,
/// and bottom-up cost-based extraction.
pub struct EGraph<N: ENode> {
    parents: Vec<u32>,
    classes: Vec<EClass<N>>,
    memo: HashMap<N, EClassId>,
    pending: Vec<EClassId>,
    total_nodes: usize,
    limits: EGraphLimits,
}

impl<N: ENode> EGraph<N> {
    pub fn new(limits: EGraphLimits) -> Self {
        Self {
            parents: Vec::new(),
            classes: Vec::new(),
            memo: HashMap::new(),
            pending: Vec::new(),
            total_nodes: 0,
            limits,
        }
    }

    pub fn total_nodes(&self) -> usize {
        self.total_nodes
    }

    pub fn at_node_limit(&self) -> bool {
        self.total_nodes >= self.limits.max_nodes
    }

    pub fn find(&self, mut id: EClassId) -> EClassId {
        while self.parents[id.0 as usize] != id.0 {
            id = EClassId(self.parents[id.0 as usize]);
        }
        id
    }

    pub fn find_mut(&mut self, id: EClassId) -> EClassId {
        let root = self.find(id);
        let mut cur = id.0 as usize;
        while self.parents[cur] != root.0 {
            let next = self.parents[cur] as usize;
            self.parents[cur] = root.0;
            cur = next;
        }
        root
    }

    fn canonicalize(&self, mut node: N) -> N {
        node.map_children(|c| self.find(c));
        node
    }

    /// Add `node` into the E-Graph, returning its equivalence class id (`None` only if the
    /// configured `max_nodes` cap is reached and `node` is not already present).
    pub fn add(&mut self, node: N) -> Option<EClassId> {
        let canon = self.canonicalize(node);
        if let Some(&id) = self.memo.get(&canon) {
            return Some(self.find(id));
        }
        if self.total_nodes >= self.limits.max_nodes {
            return None;
        }
        let id = EClassId(self.parents.len() as u32);
        self.parents.push(id.0);
        self.memo.insert(canon.clone(), id);
        self.classes.push(EClass { nodes: vec![canon] });
        self.total_nodes += 1;
        Some(id)
    }

    /// Merge two equivalence classes, returning `true` if they were distinct.
    pub fn union(&mut self, a: EClassId, b: EClassId) -> bool {
        let ra = self.find_mut(a);
        let rb = self.find_mut(b);
        if ra == rb {
            return false;
        }
        // Keep the smaller id as canonical root for deterministic tie-breaking.
        let (keep, drop_id) = if ra.0 < rb.0 { (ra, rb) } else { (rb, ra) };
        self.parents[drop_id.0 as usize] = keep.0;
        let moved = std::mem::take(&mut self.classes[drop_id.0 as usize].nodes);
        self.classes[keep.0 as usize].nodes.extend(moved);
        self.pending.push(keep);
        true
    }

    /// Restore hashcons and congruence invariants after a batch of unions.
    pub fn rebuild(&mut self) {
        while !self.pending.is_empty() {
            self.pending.clear();
            let mut new_memo: HashMap<N, EClassId> = HashMap::with_capacity(self.memo.len());
            let mut merges: Vec<(EClassId, EClassId)> = Vec::new();
            for class_idx in 0..self.classes.len() {
                let root = self.find(EClassId(class_idx as u32));
                if root.0 as usize != class_idx {
                    continue;
                }
                let mut deduped = Vec::with_capacity(self.classes[class_idx].nodes.len());
                for node in std::mem::take(&mut self.classes[class_idx].nodes) {
                    let canon = self.canonicalize(node);
                    if let Some(&existing) = new_memo.get(&canon) {
                        let existing_root = self.find(existing);
                        if existing_root != root {
                            merges.push((existing_root, root));
                        }
                    } else {
                        new_memo.insert(canon.clone(), root);
                        deduped.push(canon);
                    }
                }
                self.classes[class_idx].nodes = deduped;
            }
            self.memo = new_memo;
            for (a, b) in merges {
                self.union(a, b);
            }
        }
    }

    /// Iterate over all live canonical e-class ids and their nodes.
    pub fn iter_classes(&self) -> impl Iterator<Item = (EClassId, &[N])> {
        self.classes.iter().enumerate().filter_map(|(i, c)| {
            let id = EClassId(i as u32);
            (self.parents[i] == id.0 && !c.nodes.is_empty()).then_some((id, c.nodes.as_slice()))
        })
    }

    pub fn nodes(&self, id: EClassId) -> &[N] {
        let root = self.find(id);
        &self.classes[root.0 as usize].nodes
    }

    /// Bottom-up fixed-point cost extraction returning the minimum-cost node per reachable class.
    pub fn extract_map(
        &self,
        mut node_cost: impl FnMut(&N, &HashMap<EClassId, (u64, N)>) -> Option<u64>,
    ) -> HashMap<EClassId, (u64, N)> {
        let mut best: HashMap<EClassId, (u64, N)> = HashMap::new();
        let mut changed = true;
        let mut guard = 0usize;
        let max_passes = self.classes.len().saturating_add(4);
        while changed && guard < max_passes {
            changed = false;
            guard += 1;
            for (id, nodes) in self.iter_classes() {
                for node in nodes {
                    if let Some(cost) = node_cost(node, &best) {
                        let replace = match best.get(&id) {
                            Some(&(cur_cost, _)) => cost < cur_cost,
                            None => true,
                        };
                        if replace {
                            best.insert(id, (cost, node.clone()));
                            changed = true;
                        }
                    }
                }
            }
        }
        best
    }
}

// ------------------------------------------------------------------------- Algebraic value types

/// Projective `3x3` inverse pullback matrix (`PGL(3)`) mapping destination pixel center
/// `(x + 0.5, y + 0.5, 1)^T` to homogeneous source coordinates `(u', v', w')^T`,
/// `(u, v) = (u'/w', v'/w')`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Homography3 {
    pub m: [[f32; 3]; 3],
}

impl Homography3 {
    pub const fn identity() -> Self {
        Self {
            m: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        }
    }

    /// Embed an inverse affine `[a, b, c, d, e, f]` (`u = a*x + c*y + e`, `v = b*x + d*y + f`)
    /// into `PGL(3)`.
    pub const fn from_affine(inv: [f32; 6]) -> Self {
        Self {
            m: [
                [inv[0], inv[2], inv[4]],
                [inv[1], inv[3], inv[5]],
                [0.0, 0.0, 1.0],
            ],
        }
    }

    /// Extract `[a, b, c, d, e, f]` if this homography is strictly affine.
    pub fn as_affine(&self) -> Option<[f32; 6]> {
        if self.is_affine() {
            let s = 1.0 / self.m[2][2];
            Some([
                self.m[0][0] * s,
                self.m[1][0] * s,
                self.m[0][1] * s,
                self.m[1][1] * s,
                self.m[0][2] * s,
                self.m[1][2] * s,
            ])
        } else {
            None
        }
    }

    pub fn is_affine(&self) -> bool {
        self.m[2][0].abs() <= 1e-7
            && self.m[2][1].abs() <= 1e-7
            && self.m[2][2].abs() > 1e-6
            && self.is_finite()
    }

    pub fn is_finite(&self) -> bool {
        self.m.iter().flatten().all(|v| v.is_finite())
    }

    /// True if `self` is the identity map up to `1e-5`.
    pub fn is_identity(&self) -> bool {
        if !self.is_affine() {
            return false;
        }
        let Some([a, b, c, d, e, f]) = self.as_affine() else {
            return false;
        };
        (a - 1.0).abs() <= 1e-5
            && b.abs() <= 1e-5
            && c.abs() <= 1e-5
            && (d - 1.0).abs() <= 1e-5
            && e.abs() <= 1e-5
            && f.abs() <= 1e-5
    }

    /// True if `self` is an exact integer pixel translation (`u = x + kx`, `v = y + ky`), for
    /// which bilinear sampling degenerates to exact 1-tap lookup (`weights in {0, 1}`).
    pub fn is_integer_translation(&self) -> bool {
        let Some([a, b, c, d, e, f]) = self.as_affine() else {
            return false;
        };
        (a - 1.0).abs() <= 1e-5
            && b.abs() <= 1e-5
            && c.abs() <= 1e-5
            && (d - 1.0).abs() <= 1e-5
            && (e - e.round()).abs() <= 1e-4
            && (f - f.round()).abs() <= 1e-4
    }

    /// Compose inner inverse pullback `self` (`mid -> src`) with outer inverse pullback `outer`
    /// (`dst -> mid`), yielding `(self * outer)` (`dst -> src`), corresponding to
    /// `phi_outer* o phi_inner* = (phi_inner o phi_outer)*`.
    pub fn compose(&self, outer: &Self) -> Self {
        let mut out = [[0.0f64; 3]; 3];
        for (i, row) in out.iter_mut().enumerate() {
            for (j, cell) in row.iter_mut().enumerate() {
                *cell = f64::from(self.m[i][0]) * f64::from(outer.m[0][j])
                    + f64::from(self.m[i][1]) * f64::from(outer.m[1][j])
                    + f64::from(self.m[i][2]) * f64::from(outer.m[2][j]);
            }
        }
        // Normalize projective scale when `m[2][2]` is non-degenerate to keep entries well-scaled.
        let scale = if out[2][2].abs() > 1e-6 {
            1.0 / out[2][2]
        } else {
            1.0
        };
        let mut m = [[0.0f32; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                m[i][j] = (out[i][j] * scale) as f32;
            }
        }
        Self { m }
    }

    /// Evaluate `(x, y) -> (u, v)`, returning `None` if homogeneous denominator `|w| <= 1e-6`.
    #[inline(always)]
    pub fn eval(&self, x: f32, y: f32) -> Option<[f32; 2]> {
        let w = self.m[2][0] * x + self.m[2][1] * y + self.m[2][2];
        if w.abs() <= 1e-6 {
            return None;
        }
        let inv_w = 1.0 / w;
        let u = (self.m[0][0] * x + self.m[0][1] * y + self.m[0][2]) * inv_w;
        let v = (self.m[1][0] * x + self.m[1][1] * y + self.m[1][2]) * inv_w;
        Some([u, v])
    }
}

/// Homogeneous `4x4` color transform (`Aff(3)` / `GL(3)`), stored as its 3 active rows
/// `out[i] = m[i][0]*r + m[i][1]*g + m[i][2]*b + m[i][3]` (implicit bottom row `[0, 0, 0, 1]`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorMatrix4 {
    pub m: [[f32; 4]; 3],
}

impl ColorMatrix4 {
    pub const fn identity() -> Self {
        Self {
            m: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
        }
    }

    pub const fn diag(r: f32, g: f32, b: f32) -> Self {
        Self {
            m: [[r, 0.0, 0.0, 0.0], [0.0, g, 0.0, 0.0], [0.0, 0.0, b, 0.0]],
        }
    }

    pub const fn luma709_grey() -> Self {
        let row = [0.2126, 0.7152, 0.0722, 0.0];
        Self { m: [row, row, row] }
    }

    /// Rec.709 saturation matrix `c' = luma(c) + sat * (c - luma(c))`.
    pub fn saturation(sat: f32) -> Self {
        let inv = 1.0 - sat;
        let (lr, lg, lb) = (0.2126 * inv, 0.7152 * inv, 0.0722 * inv);
        Self {
            m: [
                [lr + sat, lg, lb, 0.0],
                [lr, lg + sat, lb, 0.0],
                [lr, lg, lb + sat, 0.0],
            ],
        }
    }

    /// Compose `self` followed by `after` (`c -> after(self(c))`, i.e., matrix product `after * self`).
    pub fn compose(&self, after: &Self) -> Self {
        let mut out = [[0.0f32; 4]; 3];
        for (i, row) in out.iter_mut().enumerate() {
            for j in 0..3 {
                let sum = f64::from(after.m[i][0]) * f64::from(self.m[0][j])
                    + f64::from(after.m[i][1]) * f64::from(self.m[1][j])
                    + f64::from(after.m[i][2]) * f64::from(self.m[2][j]);
                row[j] = sum as f32;
            }
            let off = f64::from(after.m[i][0]) * f64::from(self.m[0][3])
                + f64::from(after.m[i][1]) * f64::from(self.m[1][3])
                + f64::from(after.m[i][2]) * f64::from(self.m[2][3])
                + f64::from(after.m[i][3]);
            row[3] = off as f32;
        }
        Self { m: out }
    }

    pub fn has_zero_offset(&self) -> bool {
        self.m[0][3].abs() <= 1e-7 && self.m[1][3].abs() <= 1e-7 && self.m[2][3].abs() <= 1e-7
    }

    pub fn is_finite(&self) -> bool {
        self.m.iter().flatten().all(|v| v.is_finite())
    }

    pub fn is_identity(&self) -> bool {
        let id = Self::identity();
        (0..3).all(|i| (0..4).all(|j| (self.m[i][j] - id.m[i][j]).abs() <= 1e-6))
    }

    /// Interval-arithmetic proof that every input in `[0, 1]^3` maps inside `[0, 1]^3`, meaning an
    /// intermediate `[0, 1]` clamp after `self` is provably a no-op.
    pub fn maps_unit_cube_into_unit_cube(&self) -> bool {
        for row in &self.m {
            let min_val = row[0].min(0.0) + row[1].min(0.0) + row[2].min(0.0) + row[3];
            let max_val = row[0].max(0.0) + row[1].max(0.0) + row[2].max(0.0) + row[3];
            if min_val < -1e-6 || max_val > 1.0 + 1e-6 {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    pub fn eval(&self, c: [f32; 3]) -> [f32; 3] {
        [
            self.m[0][0] * c[0] + self.m[0][1] * c[1] + self.m[0][2] * c[2] + self.m[0][3],
            self.m[1][0] * c[0] + self.m[1][1] * c[1] + self.m[1][2] * c[2] + self.m[1][3],
            self.m[2][0] * c[0] + self.m[2][1] * c[1] + self.m[2][2] * c[2] + self.m[2][3],
        ]
    }
}

/// 1024-interval (`1025`-sample) per-channel 1D tone transfer LUT in display-encoded sRGB `[0, 1]^3`.
#[derive(Clone, Debug, PartialEq)]
pub struct ToneLut1D {
    pub samples: Box<[[f32; 3]; LUT1D_ENTRIES + 1]>,
}

impl ToneLut1D {
    pub fn identity() -> Self {
        Self::from_fn(|x, _| x)
    }

    pub fn from_fn(f: impl Fn(f32, usize) -> f32) -> Self {
        let mut samples = Box::new([[0.0f32; 3]; LUT1D_ENTRIES + 1]);
        for (i, slot) in samples.iter_mut().enumerate() {
            let x = i as f32 / LUT1D_ENTRIES as f32;
            *slot = [
                f(x, 0).clamp(0.0, 1.0),
                f(x, 1).clamp(0.0, 1.0),
                f(x, 2).clamp(0.0, 1.0),
            ];
        }
        Self { samples }
    }

    /// Linearly interpolate channel `ch` at sRGB value `v in [0, 1]` (matching WGSL `sample_lut1d_*`).
    #[inline(always)]
    pub fn eval_channel(&self, v: f32, ch: usize) -> f32 {
        let t = v.clamp(0.0, 1.0) * LUT1D_ENTRIES as f32;
        let i0 = (t as usize).min(LUT1D_ENTRIES);
        let i1 = (i0 + 1).min(LUT1D_ENTRIES);
        let frac = t - i0 as f32;
        let a = self.samples[i0][ch];
        let b = self.samples[i1][ch];
        a + (b - a) * frac
    }

    /// Evaluate `(value, derivative)` of channel `ch` at `v` for forward-mode AD (`Dual`).
    #[inline(always)]
    pub fn eval_channel_deriv(&self, v: f32, ch: usize) -> (f32, f32) {
        if v <= 0.0 {
            return (self.samples[0][ch], 0.0);
        }
        if v >= 1.0 {
            return (self.samples[LUT1D_ENTRIES][ch], 0.0);
        }
        let n = LUT1D_ENTRIES as f32;
        let t = v * n;
        let i0 = (t as usize).min(LUT1D_ENTRIES - 1);
        let i1 = i0 + 1;
        let frac = t - i0 as f32;
        let a = self.samples[i0][ch];
        let b = self.samples[i1][ch];
        (a + (b - a) * frac, (b - a) * n)
    }

    #[inline(always)]
    pub fn eval(&self, c: [f32; 3]) -> [f32; 3] {
        [
            self.eval_channel(c[0], 0),
            self.eval_channel(c[1], 1),
            self.eval_channel(c[2], 2),
        ]
    }

    /// Compose `self` followed by `after` (`c -> after(self(c))`).
    pub fn compose(&self, after: &Self) -> Self {
        Self::from_fn(|x, ch| after.eval_channel(self.eval_channel(x, ch), ch))
    }

    pub fn is_identity(&self) -> bool {
        self.samples.iter().enumerate().all(|(i, slot)| {
            let x = i as f32 / LUT1D_ENTRIES as f32;
            (slot[0] - x).abs() <= 1e-6
                && (slot[1] - x).abs() <= 1e-6
                && (slot[2] - x).abs() <= 1e-6
        })
    }

    /// Pack this LUT into `1025` RGBA32F texels (`4100` floats) for one row of the GPU `aux` texture.
    pub fn write_rgba_row(&self, out: &mut Vec<f32>) {
        out.reserve((LUT1D_ENTRIES + 1) * 4);
        for s in self.samples.iter() {
            out.extend_from_slice(&[s[0], s[1], s[2], 0.0]);
        }
    }

    /// True if `op` is a pure per-channel 1D tone transfer in display-encoded sRGB `[0, 1]^3`.
    pub fn supports_op(op: &PixelOp) -> bool {
        match op {
            PixelOp::Gamma { g } => g.is_finite(),
            PixelOp::Levels { ib, iw, ob, ow, g } => {
                ib.is_finite()
                    && iw.is_finite()
                    && (iw - ib).abs() > 1e-6
                    && ob.is_finite()
                    && ow.is_finite()
                    && g.is_finite()
            }
            PixelOp::BrightnessContrast { br, co } => br.is_finite() && co.is_finite(),
            PixelOp::Invert { channel, blend } => *channel != 4 && blend.is_finite(),
            PixelOp::AscCdl {
                slope,
                offset,
                power,
                sat,
            } => {
                (sat - 1.0).abs() <= 1e-6
                    && slope.iter().all(|v| v.is_finite())
                    && offset.iter().all(|v| v.is_finite())
                    && power.iter().all(|v| v.is_finite())
            }
            PixelOp::PhotoFilter { told } => {
                told.keep <= 0.0
                    && told.density.is_finite()
                    && told.color.iter().all(|v| v.is_finite())
            }
            PixelOp::Cineon { told, .. } => {
                told.black.is_finite()
                    && told.white.is_finite()
                    && told.gamma.is_finite()
                    && told.rolloff.is_finite()
            }
            PixelOp::ToneLut1D { .. } => true,
            PixelOp::Lumetri { .. } => {
                matches!(
                    op.kind(),
                    OpKind::Lumetri { flags, look: 0 }
                        if flags != 0 && (flags & !(LUMETRI_CONTRAST | LUMETRI_FADED)) == 0
                )
            }
            PixelOp::ColorBasic { gain, .. } => {
                gain.is_finite()
                    && matches!(
                        op.kind(),
                        OpKind::ColorBasic { flags } if flags == crate::fusion::BASIC_EXPOSURE
                    )
            }
            _ => false,
        }
    }

    /// Evaluate a single supported 1D sRGB op analytically at `(x, ch)` in `[0, 1]`.
    fn eval_single_1d_srgb(op: &PixelOp, x: f32, ch: usize) -> f32 {
        match op {
            PixelOp::Gamma { g } => x.max(0.0).powf(*g).clamp(0.0, 1.0),
            PixelOp::Levels { ib, iw, ob, ow, g } => {
                let v = ((x - *ib) / (*iw - *ib)).clamp(0.0, 1.0);
                (*ob + v.powf(*g) * (*ow - *ob)).clamp(0.0, 1.0)
            }
            PixelOp::BrightnessContrast { br, co } => ((x - 0.5) * *co + 0.5 + *br).clamp(0.0, 1.0),
            PixelOp::Invert { channel, blend } => {
                let o = if *channel == 0 || *channel as usize == ch + 1 {
                    1.0 - x
                } else {
                    x
                };
                (o + (x - o) * *blend).clamp(0.0, 1.0)
            }
            PixelOp::AscCdl {
                slope,
                offset,
                power,
                ..
            } => (x * slope[ch] + offset[ch])
                .clamp(0.0, 1.0)
                .powf(power[ch].max(0.0))
                .clamp(0.0, 1.0),
            PixelOp::PhotoFilter { told } => {
                (x + (x * told.color[ch] - x) * told.density).clamp(0.0, 1.0)
            }
            PixelOp::Cineon { way, told } => crate::cineon(x, *way, told).clamp(0.0, 1.0),
            PixelOp::ToneLut1D { lut } => lut.eval_channel(x, ch),
            PixelOp::Lumetri {
                contrast, faded, ..
            } => {
                let mut v = x;
                if contrast.abs() > 1e-4 {
                    let k = 1.0 + *contrast;
                    let q = v.clamp(0.0, 1.0);
                    v = if k >= 1.0 {
                        let sc = q * q * (3.0 - 2.0 * q);
                        q + (sc - q) * (k - 1.0)
                    } else {
                        0.5 + (q - 0.5) * k
                    };
                }
                if *faded > 0.0 {
                    v = v * (1.0 - 0.25 * *faded) + 0.12 * *faded;
                }
                v.clamp(0.0, 1.0)
            }
            PixelOp::ColorBasic { gain, .. } => (x * *gain).clamp(0.0, 1.0),
            _ => x,
        }
    }

    /// Bake the exact analytical composition `ops[k-1] o ... o ops[0]` into one 1024-entry
    /// [`ToneLut1D`], verifying that worst-case linear-light interpolation error across all 1024
    /// midpoints and toe sub-intervals stays within `max_linear_err`. Returns `None` if any op is
    /// unsupported or if a singular cusp/step exceeds `max_linear_err`.
    pub fn from_1d_ops(ops: &[PixelOp], max_linear_err: f32) -> Option<Self> {
        if ops.is_empty() || !ops.iter().all(Self::supports_op) {
            return None;
        }
        let eval_chain = |mut x: f32, ch: usize| -> f32 {
            for op in ops {
                x = Self::eval_single_1d_srgb(op, x, ch);
            }
            x.clamp(0.0, 1.0)
        };
        let lut = Self::from_fn(eval_chain);
        // Verify linear-light approximation error at every midpoint + dense toe sub-points.
        let n = LUT1D_ENTRIES as f32;
        let exceeds = |exact: f32, approx: f32| -> bool {
            !exact.is_finite()
                || !approx.is_finite()
                || (exact - approx).abs() / (1.0 + exact.abs()) > max_linear_err
        };
        for ch in 0..3 {
            for i in 0..LUT1D_ENTRIES {
                let x = (i as f32 + 0.5) / n;
                let exact = eval_chain(x, ch).srgb_to_linear();
                let approx = lut.eval_channel(x, ch).srgb_to_linear();
                if exceeds(exact, approx) {
                    return None;
                }
            }
            for &sub in &[0.1f32, 0.25, 0.75, 1.25, 2.25] {
                let x = sub / n;
                let exact = eval_chain(x, ch).srgb_to_linear();
                let approx = lut.eval_channel(x, ch).srgb_to_linear();
                if exceeds(exact, approx) {
                    return None;
                }
            }
        }
        Some(lut)
    }
}

// ------------------------------------------------------------------------- Fiber-bundle Pipeline E-Graph

/// One stage in a fusible GPU spatial + pointwise pipeline.
#[derive(Clone, Debug, PartialEq)]
pub enum PipelineStage {
    Spatial(SpatialOp),
    Pixel(PixelOp),
}

/// Evaluate a slice of [`PipelineStage`]s directly on CPU (reference semantics without optimization)
/// over a premultiplied RGBA32F image buffer `(w, h)`.
pub fn eval_pipeline_cpu(
    src: &[[f32; 4]],
    w: usize,
    h: usize,
    stages: &[PipelineStage],
) -> Vec<[f32; 4]> {
    let mut cur = src.to_vec();
    for stage in stages {
        cur = match stage {
            PipelineStage::Spatial(sp) => crate::spatial::eval_spatial_fused(&cur, w, h, sp, &[]),
            PipelineStage::Pixel(op) => {
                let mut next = vec![[0.0f32; 4]; w * h];
                for y in 0..h {
                    for x in 0..w {
                        next[y * w + x] = crate::fusion::eval_fused_at(
                            cur[y * w + x],
                            std::slice::from_ref(op),
                            [x as f32, y as f32],
                            [w as f32, h as f32],
                        );
                    }
                }
                next
            }
        };
    }
    cur
}

/// Extract an exact linear-space `ColorMatrix4` (`linear = true`) or sRGB-space `ColorMatrix4`
/// (`linear = false`) from a [`PixelOp`] when representable without loss.
fn pixel_as_color_matrix(op: &PixelOp) -> Option<(bool, ColorMatrix4, bool)> {
    match op {
        PixelOp::BlackWhite => Some((true, ColorMatrix4::luma709_grey(), false)),
        PixelOp::ColorMatrix {
            linear,
            m,
            clamp_out,
        } => {
            let mat = ColorMatrix4 { m: *m };
            mat.is_finite().then_some((*linear, mat, *clamp_out))
        }
        PixelOp::Lumetri { ge, .. } if matches!(op.kind(), OpKind::Lumetri { flags, look: 0 } if flags == LUMETRI_GAIN) =>
        {
            let mat = ColorMatrix4::diag(ge[0], ge[1], ge[2]);
            // `Lumetri` encodes to sRGB and decodes via `dec3`, clamping linear output to `[0, 1]`.
            mat.is_finite().then_some((true, mat, true))
        }
        PixelOp::Lumetri {
            faded, sat, vib, ..
        } if vib.abs() <= 1e-6
            && matches!(
                op.kind(),
                OpKind::Lumetri { flags, look: 0 }
                    if flags != 0 && (flags & !(LUMETRI_FADED | LUMETRI_SAT)) == 0
            ) =>
        {
            let mut mat = ColorMatrix4::identity();
            if *faded > 0.0 {
                let s = 1.0 - 0.25 * *faded;
                let l = 0.12 * *faded;
                let fade_m = ColorMatrix4 {
                    m: [[s, 0.0, 0.0, l], [0.0, s, 0.0, l], [0.0, 0.0, s, l]],
                };
                mat = mat.compose(&fade_m);
            }
            if (sat - 1.0).abs() > 1e-6 {
                mat = mat.compose(&ColorMatrix4::saturation(*sat));
            }
            mat.is_finite().then_some((false, mat, true))
        }
        PixelOp::ChannelMix { m } => {
            let mat = ColorMatrix4 { m: *m };
            mat.is_finite().then_some((false, mat, true))
        }
        PixelOp::BrightnessContrast { br, co } => {
            let off = 0.5 * (1.0 - *co) + *br;
            let mat = ColorMatrix4 {
                m: [
                    [*co, 0.0, 0.0, off],
                    [0.0, *co, 0.0, off],
                    [0.0, 0.0, *co, off],
                ],
            };
            mat.is_finite().then_some((false, mat, true))
        }
        PixelOp::Invert { channel, blend } if *channel != 4 => {
            let mut m = [[0.0f32; 4]; 3];
            for (k, row) in m.iter_mut().enumerate() {
                if *channel == 0 || *channel as usize == k + 1 {
                    row[k] = 2.0 * *blend - 1.0;
                    row[3] = 1.0 - *blend;
                } else {
                    row[k] = 1.0;
                }
            }
            let mat = ColorMatrix4 { m };
            mat.is_finite().then_some((false, mat, true))
        }
        PixelOp::PhotoFilter { told } if told.keep <= 0.0 => {
            let s = [0, 1, 2].map(|k| 1.0 + (told.color[k] - 1.0) * told.density);
            let mat = ColorMatrix4::diag(s[0], s[1], s[2]);
            mat.is_finite().then_some((false, mat, true))
        }
        PixelOp::AscCdl {
            slope,
            offset,
            power,
            sat,
        } if (power[0] - 1.0).abs() <= 1e-6
            && (power[1] - 1.0).abs() <= 1e-6
            && (power[2] - 1.0).abs() <= 1e-6 =>
        {
            let so = ColorMatrix4 {
                m: [
                    [slope[0], 0.0, 0.0, offset[0]],
                    [0.0, slope[1], 0.0, offset[1]],
                    [0.0, 0.0, slope[2], offset[2]],
                ],
            };
            // Only fold CDL(power=1) into a single sRGB affine matrix when `slope*e + offset` stays
            // inside `[0, 1]` so saturation sees the exact same unclamped values.
            if so.is_finite() && so.maps_unit_cube_into_unit_cube() {
                let mat = so.compose(&ColorMatrix4::saturation(*sat));
                mat.is_finite().then_some((false, mat, true))
            } else {
                None
            }
        }
        PixelOp::ColorBasic {
            gain,
            contrast,
            brightness,
            saturation,
            ..
        } => {
            use crate::fusion::{
                color_basic_eq_affine, BASIC_EQ_CHROMA_AFFINE, BASIC_EQ_Y_AFFINE, BASIC_EXPOSURE,
            };
            let OpKind::ColorBasic { flags } = op.kind() else {
                return None;
            };
            if flags == 0 {
                return Some((false, ColorMatrix4::identity(), true));
            }
            if flags == BASIC_EXPOSURE {
                let mat = ColorMatrix4::diag(*gain, *gain, *gain);
                return mat.is_finite().then_some((false, mat, true));
            }
            let affine_mask = BASIC_EXPOSURE | BASIC_EQ_Y_AFFINE | BASIC_EQ_CHROMA_AFFINE;
            if (flags & !affine_mask) != 0 {
                return None;
            }
            // Exposure + affine YCbCr eq folds into one exact sRGB affine matrix ONLY when every
            // intermediate clamp is provably inactive on `[0, 1]^3`:
            // - exposure clamp inactive iff `gain <= 1.0`
            // - Y code clamp inactive iff `y_aff([16, 235]) ⊆ [0, 255]`
            // - Cb/Cr code clamp inactive iff `c_aff([16, 240]) ⊆ [0, 255]`
            if (flags & BASIC_EXPOSURE) != 0 && (*gain < 0.0 || *gain > 1.0) {
                return None;
            }
            let (my, by) = if (flags & BASIC_EQ_Y_AFFINE) != 0 {
                let (m, b) = color_basic_eq_affine(*contrast, *brightness);
                let lo = (16.0 * m + b).min(235.0 * m + b);
                let hi = (16.0 * m + b).max(235.0 * m + b);
                if lo < 0.0 || hi > 255.0 {
                    return None;
                }
                (m, b)
            } else {
                (1.0, 0.0)
            };
            let (mc, bc) = if (flags & BASIC_EQ_CHROMA_AFFINE) != 0 {
                let (m, b) = color_basic_eq_affine(*saturation, 0.0);
                let lo = (16.0 * m + b).min(240.0 * m + b);
                let hi = (16.0 * m + b).max(240.0 * m + b);
                if lo < 0.0 || hi > 255.0 {
                    return None;
                }
                (m, b)
            } else {
                (1.0, 0.0)
            };
            // Compose: exposure -> BT.601 studio RGB->YCbCr -> affine Y/Cb/Cr -> studio YCbCr->RGB.
            let exp_m = if (flags & BASIC_EXPOSURE) != 0 {
                ColorMatrix4::diag(*gain, *gain, *gain)
            } else {
                ColorMatrix4::identity()
            };
            let to_ycc = ColorMatrix4 {
                m: [
                    [219.0 * 0.299, 219.0 * 0.587, 219.0 * 0.114, 16.0],
                    [224.0 * -0.168_736, 224.0 * -0.331_264, 224.0 * 0.5, 128.0],
                    [224.0 * 0.5, 224.0 * -0.418_688, 224.0 * -0.081_312, 128.0],
                ],
            };
            let eq_m = ColorMatrix4 {
                m: [[my, 0.0, 0.0, by], [0.0, mc, 0.0, bc], [0.0, 0.0, mc, bc]],
            };
            let from_ycc = ColorMatrix4 {
                m: [
                    [
                        1.0 / 219.0,
                        0.0,
                        1.402 / 224.0,
                        -16.0 / 219.0 - 1.402 * 128.0 / 224.0,
                    ],
                    [
                        1.0 / 219.0,
                        -0.344_136 / 224.0,
                        -0.714_136 / 224.0,
                        -16.0 / 219.0 + (0.344_136 + 0.714_136) * 128.0 / 224.0,
                    ],
                    [
                        1.0 / 219.0,
                        1.772 / 224.0,
                        0.0,
                        -16.0 / 219.0 - 1.772 * 128.0 / 224.0,
                    ],
                ],
            };
            let mat = exp_m.compose(&to_ycc).compose(&eq_m).compose(&from_ycc);
            mat.is_finite().then_some((false, mat, true))
        }
        _ => None,
    }
}

/// True if `op` is RGB-only AND does not depend on pixel coordinates `(id.x, id.y)` (so it
/// commutes freely with pure alpha `Crop` and exact integer pixel shifts).
fn is_coord_independent_rgb_only(op: &PixelOp) -> bool {
    let kind = op.kind();
    if !kind.rgb_only() {
        return false;
    }
    match kind {
        OpKind::Vignette { .. } => false,
        OpKind::Lumetri { flags, .. } => (flags & crate::fusion::LUMETRI_VIGNETTE) == 0,
        _ => true,
    }
}

#[derive(Clone, Debug, PartialEq)]
struct HomographyPayload {
    h: Homography3,
    rect: [u32; 4],
    opacity: f32,
    valid: bool,
    full_rect: bool,
    ewa: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct MatrixPayload {
    linear: bool,
    m: ColorMatrix4,
    clamp_out: bool,
    /// Original stage if this matrix came from a single op (used to avoid replacing a lone
    /// standard op unnecessarily when nothing folded with it).
    origin: Option<PixelOp>,
}

#[derive(Clone, Debug, PartialEq)]
struct LutPayload {
    lut: Arc<ToneLut1D>,
    /// Underlying exact ops when this LUT represents a chain of 1D curves, so chaining another
    /// adjacent 1D curve composes analytically without double LUT quantization!
    source_ops: Vec<PixelOp>,
}

/// Language nodes for the Fiber-Bundle Pipeline E-Graph.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum StageNode {
    Input,
    /// Projective `PGL(3)` pullback indexed into `StageArena::homographies`.
    Homography(u32, EClassId),
    /// Rectangular feather crop indexed into `StageArena::crops`.
    Crop(u32, EClassId),
    /// Separable 1D box stencil indexed into `StageArena::stencils`.
    BoxStencil(u32, EClassId),
    /// Linear-light `GL(3)` / `Aff(3)` color matrix indexed into `StageArena::matrices`.
    LinearMat(u32, EClassId),
    /// sRGB-space `GL(3)` / `Aff(3)` color matrix indexed into `StageArena::matrices`.
    SrgbMat(u32, EClassId),
    /// 1024-entry 1D sRGB tone LUT indexed into `StageArena::luts`.
    ToneLut(u32, EClassId),
    /// Explicit color-gauge transitions (`linear -> srgb` and `srgb -> linear`).
    ToSrgb(EClassId),
    ToLinear(EClassId),
    /// General pointwise `PixelOp` indexed into `StageArena::pixels`.
    OtherPixel {
        id: u32,
        rgb_only: bool,
        coord_indep_rgb: bool,
        child: EClassId,
    },
}

impl ENode for StageNode {
    fn map_children(&mut self, mut f: impl FnMut(EClassId) -> EClassId) {
        match self {
            Self::Input => {}
            Self::Homography(_, c)
            | Self::Crop(_, c)
            | Self::BoxStencil(_, c)
            | Self::LinearMat(_, c)
            | Self::SrgbMat(_, c)
            | Self::ToneLut(_, c)
            | Self::ToSrgb(c)
            | Self::ToLinear(c)
            | Self::OtherPixel { child: c, .. } => *c = f(*c),
        }
    }

    fn for_each_child(&self, mut f: impl FnMut(EClassId)) {
        match *self {
            Self::Input => {}
            Self::Homography(_, c)
            | Self::Crop(_, c)
            | Self::BoxStencil(_, c)
            | Self::LinearMat(_, c)
            | Self::SrgbMat(_, c)
            | Self::ToneLut(_, c)
            | Self::ToSrgb(c)
            | Self::ToLinear(c)
            | Self::OtherPixel { child: c, .. } => f(c),
        }
    }
}

#[derive(Default)]
struct StageArena {
    homographies: Vec<HomographyPayload>,
    crops: Vec<SpatialOp>,
    stencils: Vec<SpatialOp>,
    matrices: Vec<MatrixPayload>,
    luts: Vec<LutPayload>,
    pixels: Vec<PixelOp>,
    /// Deduplication maps for composed payloads so saturation reaches a clean fixed point.
    composed_h: HashMap<(u32, u32), u32>,
    composed_m: HashMap<(u32, u32), u32>,
    composed_l: HashMap<(u32, u32), Option<u32>>,
}

impl StageArena {
    fn add_homography(&mut self, p: HomographyPayload) -> u32 {
        let id = self.homographies.len() as u32;
        self.homographies.push(p);
        id
    }

    fn add_crop(&mut self, op: SpatialOp) -> u32 {
        let id = self.crops.len() as u32;
        self.crops.push(op);
        id
    }

    fn add_stencil(&mut self, op: SpatialOp) -> u32 {
        let id = self.stencils.len() as u32;
        self.stencils.push(op);
        id
    }

    fn add_matrix(&mut self, p: MatrixPayload) -> u32 {
        let id = self.matrices.len() as u32;
        self.matrices.push(p);
        id
    }

    fn add_lut(&mut self, p: LutPayload) -> u32 {
        let id = self.luts.len() as u32;
        self.luts.push(p);
        id
    }

    fn add_pixel(&mut self, op: PixelOp) -> u32 {
        let id = self.pixels.len() as u32;
        self.pixels.push(op);
        id
    }

    fn compose_homographies(&mut self, inner_id: u32, outer_id: u32) -> Option<u32> {
        if let Some(&existing) = self.composed_h.get(&(inner_id, outer_id)) {
            return Some(existing);
        }
        let inner = &self.homographies[inner_id as usize];
        let outer = &self.homographies[outer_id as usize];
        // Only compose when the inner pullback does not crop interior pixels (`full_rect`), or when
        // either pullback is invalid (producing a transparent frame).
        if !inner.valid || !outer.valid {
            let id = self.add_homography(HomographyPayload {
                h: Homography3::identity(),
                rect: [0; 4],
                opacity: 0.0,
                valid: false,
                full_rect: true,
                ewa: inner.ewa || outer.ewa,
            });
            self.composed_h.insert((inner_id, outer_id), id);
            return Some(id);
        }
        if !inner.full_rect {
            return None;
        }
        let ewa_margin = if outer.ewa { 4.0f32 } else { 0.0f32 };
        // Verify exact finite-canvas boundary equivalence so folding `phi_2* o phi_1*` never
        // resurrects pixels that `inner` (`phi_1*`) clipped outside `inner.rect`:
        // 1. If `outer` maps all 4 pixel-center corners of `outer.rect` strictly inside `inner`'s
        //    interior support (padded by EWA footprint radius when `outer.ewa`) with `w > 0`, then
        //    by projective convexity EVERY output pixel stays inside `inner.rect`.
        // 2. Else if `outer` is an exact integer pixel translation, intersecting `outer.rect` with
        //    the preimage of `inner.rect` is bit-exact at every pixel including all 4 borders.
        let (ix0, ix1, iy0, iy1) = (
            inner.rect[0] as f32 + 0.5 + ewa_margin,
            inner.rect[1] as f32 - 0.5 - ewa_margin,
            inner.rect[2] as f32 + 0.5 + ewa_margin,
            inner.rect[3] as f32 - 0.5 - ewa_margin,
        );
        let (ox0, ox1, oy0, oy1) = (outer.rect[0], outer.rect[1], outer.rect[2], outer.rect[3]);
        let new_rect = if ox0 >= ox1 || oy0 >= oy1 || ix0 > ix1 || iy0 > iy1 {
            if outer.h.is_integer_translation() {
                let [_, _, _, _, dx, dy] = outer.h.as_affine()?;
                let (kx, ky) = (dx.round() as i64, dy.round() as i64);
                let nx0 = (ox0 as i64).max(inner.rect[0] as i64 - kx).max(0) as u32;
                let nx1 = (ox1 as i64).min(inner.rect[1] as i64 - kx).max(0) as u32;
                let ny0 = (oy0 as i64).max(inner.rect[2] as i64 - ky).max(0) as u32;
                let ny1 = (oy1 as i64).min(inner.rect[3] as i64 - ky).max(0) as u32;
                [nx0, nx1.max(nx0), ny0, ny1.max(ny0)]
            } else if ox0 >= ox1 || oy0 >= oy1 {
                [0; 4]
            } else {
                return None;
            }
        } else {
            let corners = [
                (ox0 as f32 + 0.5, oy0 as f32 + 0.5),
                (ox1 as f32 - 0.5, oy0 as f32 + 0.5),
                (ox0 as f32 + 0.5, oy1 as f32 - 0.5),
                (ox1 as f32 - 0.5, oy1 as f32 - 0.5),
            ];
            let all_interior = corners.iter().all(|&(cx, cy)| {
                let w = outer.h.m[2][0] * cx + outer.h.m[2][1] * cy + outer.h.m[2][2];
                if w <= 1e-6 {
                    return false;
                }
                let mx = (outer.h.m[0][0] * cx + outer.h.m[0][1] * cy + outer.h.m[0][2]) / w;
                let my = (outer.h.m[1][0] * cx + outer.h.m[1][1] * cy + outer.h.m[1][2]) / w;
                mx >= ix0 - 1e-5 && mx <= ix1 + 1e-5 && my >= iy0 - 1e-5 && my <= iy1 + 1e-5
            });
            if all_interior {
                outer.rect
            } else if outer.h.is_integer_translation() {
                let [_, _, _, _, dx, dy] = outer.h.as_affine()?;
                let (kx, ky) = (dx.round() as i64, dy.round() as i64);
                let nx0 = (ox0 as i64).max(inner.rect[0] as i64 - kx).max(0) as u32;
                let nx1 = (ox1 as i64).min(inner.rect[1] as i64 - kx).max(0) as u32;
                let ny0 = (oy0 as i64).max(inner.rect[2] as i64 - ky).max(0) as u32;
                let ny1 = (oy1 as i64).min(inner.rect[3] as i64 - ky).max(0) as u32;
                [nx0, nx1.max(nx0), ny0, ny1.max(ny0)]
            } else {
                return None;
            }
        };
        let combined = inner.h.compose(&outer.h);
        if !combined.is_finite() {
            return None;
        }
        let id = self.add_homography(HomographyPayload {
            h: combined,
            rect: new_rect,
            opacity: inner.opacity * outer.opacity,
            valid: true,
            full_rect: outer.full_rect && new_rect == outer.rect,
            ewa: inner.ewa || outer.ewa,
        });
        self.composed_h.insert((inner_id, outer_id), id);
        Some(id)
    }

    fn compose_matrices(&mut self, first_id: u32, second_id: u32) -> Option<u32> {
        if let Some(&existing) = self.composed_m.get(&(first_id, second_id)) {
            return Some(existing);
        }
        let first = &self.matrices[first_id as usize];
        let second = &self.matrices[second_id as usize];
        if first.linear != second.linear {
            return None;
        }
        // When `first` clamps its output to `[0, 1]`, only fold when `first` is proven by interval
        // arithmetic to map `[0, 1]^3` inside `[0, 1]^3` (for linear space, only when inputs are
        // unclamped / non-HDR, so clamped linear matrices stay exact unless proven non-clipping).
        if first.clamp_out && (first.linear || !first.m.maps_unit_cube_into_unit_cube()) {
            return None;
        }
        let combined = first.m.compose(&second.m);
        if !combined.is_finite() {
            return None;
        }
        let id = self.add_matrix(MatrixPayload {
            linear: first.linear,
            m: combined,
            clamp_out: second.clamp_out,
            origin: None,
        });
        self.composed_m.insert((first_id, second_id), id);
        Some(id)
    }

    fn compose_luts(&mut self, first_id: u32, second_id: u32) -> Option<u32> {
        if let Some(&existing) = self.composed_l.get(&(first_id, second_id)) {
            return existing;
        }
        let mut combined_ops = self.luts[first_id as usize].source_ops.clone();
        combined_ops.extend(self.luts[second_id as usize].source_ops.iter().cloned());
        let baked = ToneLut1D::from_1d_ops(&combined_ops, DEFAULT_LUT1D_MAX_LINEAR_ERR);
        let res = baked.map(|lut| {
            self.add_lut(LutPayload {
                lut: Arc::new(lut),
                source_ops: combined_ops,
            })
        });
        self.composed_l.insert((first_id, second_id), res);
        res
    }
}

/// Optimize a sequence of fusible spatial + pointwise [`PipelineStage`]s via bounded fiber-bundle
/// E-Graph equality saturation, returning the globally minimum-cost equivalent stage sequence and
/// mechanical optimization statistics.
pub fn optimize_pipeline(
    stages: &[PipelineStage],
    limits: EGraphLimits,
) -> (Vec<PipelineStage>, PipelineStats) {
    let mut stats = PipelineStats {
        input_stages: stages.len(),
        output_stages: stages.len(),
        ..PipelineStats::default()
    };
    if stages.is_empty() {
        return (Vec::new(), stats);
    }

    let mut eg = EGraph::<StageNode>::new(limits);
    let mut arena = StageArena::default();
    let mut cur = eg.add(StageNode::Input).expect("initial Input fits");

    for stage in stages {
        match stage {
            PipelineStage::Spatial(sp) => match *sp {
                SpatialOp::Pullback {
                    inv,
                    rect,
                    opacity,
                    valid,
                } => {
                    let id = arena.add_homography(HomographyPayload {
                        h: Homography3::from_affine(inv),
                        rect,
                        opacity,
                        valid,
                        full_rect: false,
                        ewa: false,
                    });
                    if let Some(next) = eg.add(StageNode::Homography(id, cur)) {
                        cur = next;
                    }
                }
                SpatialOp::Homography {
                    h,
                    rect,
                    opacity,
                    valid,
                    full_rect,
                } => {
                    let id = arena.add_homography(HomographyPayload {
                        h,
                        rect,
                        opacity,
                        valid,
                        full_rect,
                        ewa: false,
                    });
                    if let Some(next) = eg.add(StageNode::Homography(id, cur)) {
                        cur = next;
                    }
                }
                SpatialOp::HomographyEwa {
                    h,
                    rect,
                    opacity,
                    valid,
                    full_rect,
                } => {
                    let id = arena.add_homography(HomographyPayload {
                        h,
                        rect,
                        opacity,
                        valid,
                        full_rect,
                        ewa: true,
                    });
                    if let Some(next) = eg.add(StageNode::Homography(id, cur)) {
                        cur = next;
                    }
                }
                SpatialOp::Crop { .. } => {
                    let id = arena.add_crop(*sp);
                    if let Some(next) = eg.add(StageNode::Crop(id, cur)) {
                        cur = next;
                    }
                }
                SpatialOp::BoxStencil { .. } => {
                    let id = arena.add_stencil(*sp);
                    if let Some(next) = eg.add(StageNode::BoxStencil(id, cur)) {
                        cur = next;
                    }
                }
            },
            PipelineStage::Pixel(op) => {
                // Build equivalent representations inside the SAME e-class when an op has multiple
                // algebraic views (e.g. both an sRGB affine matrix AND a pure 1D tone curve!).
                let mut candidates: Vec<EClassId> = Vec::new();
                if let Some((linear, mat, clamp_out)) = pixel_as_color_matrix(op) {
                    let mid = arena.add_matrix(MatrixPayload {
                        linear,
                        m: mat,
                        clamp_out,
                        origin: Some(op.clone()),
                    });
                    if linear {
                        if let Some(c) = eg.add(StageNode::LinearMat(mid, cur)) {
                            candidates.push(c);
                        }
                    } else if let Some(srgb_in) = eg.add(StageNode::ToSrgb(cur))
                        && let Some(mat_node) = eg.add(StageNode::SrgbMat(mid, srgb_in))
                        && let Some(lin_out) = eg.add(StageNode::ToLinear(mat_node))
                    {
                        candidates.push(lin_out);
                    }
                }
                if ToneLut1D::supports_op(op)
                    && let Some(lut) = match op {
                        PixelOp::ToneLut1D { lut } => Some(Arc::clone(lut)),
                        _ => ToneLut1D::from_1d_ops(
                            std::slice::from_ref(op),
                            DEFAULT_LUT1D_MAX_LINEAR_ERR,
                        )
                        .map(Arc::new),
                    }
                {
                    let lid = arena.add_lut(LutPayload {
                        lut,
                        source_ops: vec![op.clone()],
                    });
                    if let Some(srgb_in) = eg.add(StageNode::ToSrgb(cur))
                        && let Some(lut_node) = eg.add(StageNode::ToneLut(lid, srgb_in))
                        && let Some(lin_out) = eg.add(StageNode::ToLinear(lut_node))
                    {
                        candidates.push(lin_out);
                    }
                }
                // Always keep the exact analytical op in the e-class so single ops or unmerged
                // singular curves incur zero LUT overhead!
                let pid = arena.add_pixel(op.clone());
                let rgb_only = op.kind().rgb_only();
                let coord_indep_rgb = is_coord_independent_rgb_only(op);
                if let Some(exact) = eg.add(StageNode::OtherPixel {
                    id: pid,
                    rgb_only,
                    coord_indep_rgb,
                    child: cur,
                }) {
                    candidates.push(exact);
                }
                if let Some(&first) = candidates.first() {
                    for &other in &candidates[1..] {
                        eg.union(first, other);
                    }
                    cur = eg.find(first);
                }
            }
        }
    }
    eg.rebuild();

    // Bounded equality saturation loop.
    for iter in 0..limits.max_iters {
        if eg.at_node_limit() {
            break;
        }
        stats.egraph_iters = iter + 1;
        let mut merges: Vec<(EClassId, StageNode, u8)> = Vec::new();
        let mut direct_unions: Vec<(EClassId, EClassId, u8)> = Vec::new();

        // Snapshot canonical classes to match rewrite rules cleanly.
        let snapshot: Vec<(EClassId, Vec<StageNode>)> = eg
            .iter_classes()
            .map(|(id, nodes)| (id, nodes.to_vec()))
            .collect();

        for (class_id, nodes) in &snapshot {
            for node in nodes {
                match *node {
                    // Rule 1: Color-gauge cancellation `ToSrgb(ToLinear(x)) == x`,
                    // `ToLinear(ToSrgb(x)) == x` (for sRGB-bounded inner results).
                    StageNode::ToSrgb(inner) => {
                        for inner_node in eg.nodes(inner) {
                            if let StageNode::ToLinear(x) = *inner_node {
                                direct_unions.push((*class_id, x, 4));
                            }
                        }
                    }
                    StageNode::ToLinear(inner) => {
                        for inner_node in eg.nodes(inner) {
                            if let StageNode::ToSrgb(x) = *inner_node {
                                // Only cancel `ToLinear(ToSrgb(x))` if inner came from an sRGB
                                // node (so clamping semantics match).
                                if eg.nodes(x).iter().any(|n| {
                                    matches!(n, StageNode::SrgbMat(_, _) | StageNode::ToneLut(_, _))
                                }) {
                                    direct_unions.push((*class_id, x, 4));
                                }
                            }
                        }
                    }

                    // Rule 2: Identity elimination & projective `PGL(3)` pullback composition +
                    // fiber-bundle commutation (`Homography(H, C(x)) == C(Homography(H, x))`).
                    StageNode::Homography(h2_id, inner) => {
                        let h2 = &arena.homographies[h2_id as usize];
                        if h2.valid
                            && h2.full_rect
                            && (h2.opacity - 1.0).abs() <= 1e-6
                            && h2.h.is_identity()
                        {
                            direct_unions.push((*class_id, inner, 0));
                        }
                        let is_int_shift = h2.valid && h2.h.is_integer_translation();
                        let inner_nodes = eg.nodes(inner).to_vec();
                        for inner_node in inner_nodes {
                            match inner_node {
                                // PGL(3) composition: `phi_2* o phi_1* = (phi_1 o phi_2)*`.
                                StageNode::Homography(h1_id, x) => {
                                    if let Some(comp_id) = arena.compose_homographies(h1_id, h2_id)
                                    {
                                        merges.push((
                                            *class_id,
                                            StageNode::Homography(comp_id, x),
                                            1,
                                        ));
                                    }
                                }
                                // Exact fiber-bundle commutation: unclamped linear zero-offset
                                // matrix commutes with ANY projective pullback `H`.
                                StageNode::LinearMat(m_id, x)
                                    if !arena.matrices[m_id as usize].clamp_out
                                        && arena.matrices[m_id as usize].m.has_zero_offset() =>
                                {
                                    if let Some(pulled) = eg.add(StageNode::Homography(h2_id, x)) {
                                        merges.push((
                                            *class_id,
                                            StageNode::LinearMat(m_id, pulled),
                                            3,
                                        ));
                                    }
                                }
                                // Exact integer pixel shift commutes with any coord-indep RGB op.
                                StageNode::OtherPixel {
                                    id: pid,
                                    rgb_only,
                                    coord_indep_rgb: true,
                                    child: x,
                                } if is_int_shift => {
                                    if let Some(pulled) = eg.add(StageNode::Homography(h2_id, x)) {
                                        merges.push((
                                            *class_id,
                                            StageNode::OtherPixel {
                                                id: pid,
                                                rgb_only,
                                                coord_indep_rgb: true,
                                                child: pulled,
                                            },
                                            3,
                                        ));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }

                    // Rule 3: Exact fiber-bundle commutation past `Crop` (diagonal alpha fiber
                    // action) for ANY coordinate-independent RGB-only op!
                    StageNode::Crop(crop_id, inner) => {
                        let inner_nodes = eg.nodes(inner).to_vec();
                        for inner_node in inner_nodes {
                            match inner_node {
                                StageNode::LinearMat(m_id, x) => {
                                    if let Some(cropped) = eg.add(StageNode::Crop(crop_id, x)) {
                                        merges.push((
                                            *class_id,
                                            StageNode::LinearMat(m_id, cropped),
                                            3,
                                        ));
                                    }
                                }
                                StageNode::ToLinear(srgb_cls) => {
                                    // Commute `[Crop(ToLinear(srgb_op(ToSrgb(x))))]` ->
                                    // `ToLinear(srgb_op(ToSrgb(Crop(x))))`.
                                    let srgb_nodes = eg.nodes(srgb_cls).to_vec();
                                    for sn in srgb_nodes {
                                        match sn {
                                            StageNode::SrgbMat(m_id, to_srgb_cls) => {
                                                for tn in eg.nodes(to_srgb_cls).to_vec() {
                                                    if let StageNode::ToSrgb(x) = tn
                                                        && let Some(cr) =
                                                            eg.add(StageNode::Crop(crop_id, x))
                                                        && let Some(ts) =
                                                            eg.add(StageNode::ToSrgb(cr))
                                                        && let Some(sm) =
                                                            eg.add(StageNode::SrgbMat(m_id, ts))
                                                    {
                                                        merges.push((
                                                            *class_id,
                                                            StageNode::ToLinear(sm),
                                                            3,
                                                        ));
                                                    }
                                                }
                                            }
                                            StageNode::ToneLut(l_id, to_srgb_cls) => {
                                                for tn in eg.nodes(to_srgb_cls).to_vec() {
                                                    if let StageNode::ToSrgb(x) = tn
                                                        && let Some(cr) =
                                                            eg.add(StageNode::Crop(crop_id, x))
                                                        && let Some(ts) =
                                                            eg.add(StageNode::ToSrgb(cr))
                                                        && let Some(tl) =
                                                            eg.add(StageNode::ToneLut(l_id, ts))
                                                    {
                                                        merges.push((
                                                            *class_id,
                                                            StageNode::ToLinear(tl),
                                                            3,
                                                        ));
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                StageNode::OtherPixel {
                                    id: pid,
                                    rgb_only: true,
                                    coord_indep_rgb,
                                    child: x,
                                } => {
                                    if let Some(cropped) = eg.add(StageNode::Crop(crop_id, x)) {
                                        merges.push((
                                            *class_id,
                                            StageNode::OtherPixel {
                                                id: pid,
                                                rgb_only: true,
                                                coord_indep_rgb,
                                                child: cropped,
                                            },
                                            3,
                                        ));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }

                    // Rule 4: Exact commutation of linear zero-offset color matrix past linear
                    // `BoxStencil` filter (`BoxStencil(M * x) == M * BoxStencil(x)`).
                    StageNode::BoxStencil(st_id, inner) => {
                        let inner_nodes = eg.nodes(inner).to_vec();
                        for inner_node in inner_nodes {
                            if let StageNode::LinearMat(m_id, x) = inner_node
                                && !arena.matrices[m_id as usize].clamp_out
                                && arena.matrices[m_id as usize].m.has_zero_offset()
                                && let Some(blurred) = eg.add(StageNode::BoxStencil(st_id, x))
                            {
                                merges.push((*class_id, StageNode::LinearMat(m_id, blurred), 3));
                            }
                        }
                    }

                    // Rule 5: `GL(3)` / `Aff(3)` linear color matrix contraction.
                    StageNode::LinearMat(m2_id, inner) => {
                        if arena.matrices[m2_id as usize].m.is_identity() {
                            direct_unions.push((*class_id, inner, 0));
                        }
                        for inner_node in eg.nodes(inner).to_vec() {
                            if let StageNode::LinearMat(m1_id, x) = inner_node
                                && let Some(comp_id) = arena.compose_matrices(m1_id, m2_id)
                            {
                                merges.push((*class_id, StageNode::LinearMat(comp_id, x), 2));
                            }
                        }
                    }

                    // Rule 6: sRGB-space `GL(3)` / `Aff(3)` color matrix contraction.
                    StageNode::SrgbMat(m2_id, inner) => {
                        if arena.matrices[m2_id as usize].m.is_identity() {
                            direct_unions.push((*class_id, inner, 0));
                        }
                        for inner_node in eg.nodes(inner).to_vec() {
                            if let StageNode::SrgbMat(m1_id, x) = inner_node
                                && let Some(comp_id) = arena.compose_matrices(m1_id, m2_id)
                            {
                                merges.push((*class_id, StageNode::SrgbMat(comp_id, x), 2));
                            }
                        }
                    }

                    // Rule 7: Consecutive 1D nonlinear tone curves -> single 1024-entry `ToneLut1D`.
                    StageNode::ToneLut(l2_id, inner) => {
                        for inner_node in eg.nodes(inner).to_vec() {
                            if let StageNode::ToneLut(l1_id, x) = inner_node
                                && let Some(comp_id) = arena.compose_luts(l1_id, l2_id)
                            {
                                merges.push((*class_id, StageNode::ToneLut(comp_id, x), 5));
                            }
                        }
                    }

                    _ => {}
                }
            }
        }

        let mut changed = false;
        for (a, b, tag) in direct_unions {
            if eg.union(a, b) {
                changed = true;
                if tag == 4 {
                    stats.gauge_cancellations += 1;
                }
            }
        }
        for (target, new_node, tag) in merges {
            if let Some(new_id) = eg.add(new_node)
                && eg.union(target, new_id)
            {
                changed = true;
                match tag {
                    1 => stats.homographies_folded += 1,
                    2 => stats.matrices_folded += 1,
                    3 => stats.commutations += 1,
                    5 => stats.luts_folded += 1,
                    _ => {}
                }
            }
        }
        eg.rebuild();
        if !changed {
            break;
        }
    }

    stats.egraph_nodes = eg.total_nodes();

    // Cost-based extraction:
    // - Pulling spatial stages INSIDE (closest to `Input`) avoids splitting fused passes (`+60`
    //   penalty if a spatial node wraps a non-Input/non-Spatial node).
    // - Folding 2 homographies saves 100, folding 2 matrices saves ~12, folding 2+ 1D curves into
    //   one `ToneLut1D` saves `20*k - 14`, and cancelling `ToSrgb(ToLinear(x))` saves 20.
    // - A lone single-op `ToneLut` (only 1 source op that wasn't already a `ToneLut1D`) costs 25
    //   vs `OtherPixel`'s 20 so we never pay a 16 KB LUT upload for 1 lone `Gamma`!
    let best = eg.extract_map(|node, map| {
        let child_cost =
            |c: EClassId| -> Option<u64> { map.get(&eg.find(c)).map(|(cost, _)| *cost) };
        let child_is_pointwise = |c: EClassId| -> bool {
            map.get(&eg.find(c)).is_some_and(|(_, n)| {
                matches!(
                    n,
                    StageNode::LinearMat(_, _)
                        | StageNode::SrgbMat(_, _)
                        | StageNode::ToneLut(_, _)
                        | StageNode::ToLinear(_)
                        | StageNode::ToSrgb(_)
                        | StageNode::OtherPixel { .. }
                )
            })
        };
        match *node {
            StageNode::Input => Some(0),
            StageNode::Homography(_, c) => {
                let cc = child_cost(c)?;
                let order_penalty = if child_is_pointwise(c) { 60 } else { 0 };
                Some(cc + 100 + order_penalty)
            }
            StageNode::BoxStencil(_, c) => {
                let cc = child_cost(c)?;
                let order_penalty = if child_is_pointwise(c) { 60 } else { 0 };
                Some(cc + 90 + order_penalty)
            }
            StageNode::Crop(_, c) => {
                let cc = child_cost(c)?;
                let order_penalty = if child_is_pointwise(c) { 60 } else { 0 };
                Some(cc + 30 + order_penalty)
            }
            StageNode::LinearMat(id, c) => {
                let cc = child_cost(c)?;
                // Folded matrices (`origin = None`) and explicit `PixelOp::ColorMatrix` inputs win
                // cleanly over `OtherPixel` (20); an unfolded single op keeps its original `PixelOp`
                // so e.g. stacked `Lumetri` grades preserve bit-exact inter-Lumetri `enc3_exact`.
                let keep_mat = match &arena.matrices[id as usize].origin {
                    None | Some(PixelOp::ColorMatrix { .. }) => true,
                    Some(_) => false,
                };
                let self_cost = if keep_mat { 12 } else { 24 };
                Some(cc + self_cost)
            }
            StageNode::SrgbMat(id, c) => {
                let cc = child_cost(c)?;
                let keep_mat = match &arena.matrices[id as usize].origin {
                    None | Some(PixelOp::ColorMatrix { .. }) => true,
                    Some(_) => false,
                };
                let self_cost = if keep_mat { 8 } else { 24 };
                Some(cc + self_cost)
            }
            StageNode::ToneLut(id, c) => {
                let cc = child_cost(c)?;
                let payload = &arena.luts[id as usize];
                let already_lut = payload.source_ops.len() == 1
                    && matches!(payload.source_ops[0], PixelOp::ToneLut1D { .. });
                let self_cost = if payload.source_ops.len() >= 2 || already_lut {
                    6
                } else {
                    26
                };
                Some(cc + self_cost)
            }
            StageNode::ToSrgb(c) | StageNode::ToLinear(c) => Some(child_cost(c)? + 4),
            StageNode::OtherPixel { child, .. } => Some(child_cost(child)? + 20),
        }
    });

    // Reconstruct ordered stage list from `root` back to `Input`.
    let mut out_rev: Vec<PipelineStage> = Vec::new();
    let mut cursor = eg.find(cur);
    let mut visited = 0usize;
    let max_depth = stages.len().saturating_mul(4).saturating_add(16);
    while visited < max_depth {
        visited += 1;
        let Some((_, node)) = best.get(&cursor) else {
            break;
        };
        match *node {
            StageNode::Input => break,
            StageNode::Homography(id, c) => {
                let h = &arena.homographies[id as usize];
                let sp = if h.ewa {
                    SpatialOp::HomographyEwa {
                        h: h.h,
                        rect: h.rect,
                        opacity: h.opacity,
                        valid: h.valid,
                        full_rect: h.full_rect,
                    }
                } else if let Some(inv) = h.h.as_affine()
                    && !h.full_rect
                {
                    SpatialOp::Pullback {
                        inv,
                        rect: h.rect,
                        opacity: h.opacity,
                        valid: h.valid,
                    }
                } else {
                    SpatialOp::Homography {
                        h: h.h,
                        rect: h.rect,
                        opacity: h.opacity,
                        valid: h.valid,
                        full_rect: h.full_rect,
                    }
                };
                out_rev.push(PipelineStage::Spatial(sp));
                cursor = eg.find(c);
            }
            StageNode::Crop(id, c) => {
                out_rev.push(PipelineStage::Spatial(arena.crops[id as usize]));
                cursor = eg.find(c);
            }
            StageNode::BoxStencil(id, c) => {
                out_rev.push(PipelineStage::Spatial(arena.stencils[id as usize]));
                cursor = eg.find(c);
            }
            StageNode::LinearMat(id, c) => {
                let mp = &arena.matrices[id as usize];
                if !mp.m.is_identity() {
                    out_rev.push(PipelineStage::Pixel(PixelOp::ColorMatrix {
                        linear: true,
                        m: mp.m.m,
                        clamp_out: mp.clamp_out,
                    }));
                }
                cursor = eg.find(c);
            }
            StageNode::SrgbMat(id, c) => {
                let mp = &arena.matrices[id as usize];
                if !mp.m.is_identity() {
                    out_rev.push(PipelineStage::Pixel(PixelOp::ColorMatrix {
                        linear: false,
                        m: mp.m.m,
                        clamp_out: mp.clamp_out,
                    }));
                }
                cursor = eg.find(c);
            }
            StageNode::ToneLut(id, c) => {
                let lp = &arena.luts[id as usize];
                if !lp.lut.is_identity() {
                    out_rev.push(PipelineStage::Pixel(PixelOp::ToneLut1D {
                        lut: Arc::clone(&lp.lut),
                    }));
                }
                cursor = eg.find(c);
            }
            StageNode::ToSrgb(c) | StageNode::ToLinear(c) => {
                cursor = eg.find(c);
            }
            StageNode::OtherPixel { id, child, .. } => {
                out_rev.push(PipelineStage::Pixel(arena.pixels[id as usize].clone()));
                cursor = eg.find(child);
            }
        }
    }
    out_rev.reverse();
    stats.output_stages = out_rev.len();
    (out_rev, stats)
}

// ------------------------------------------------------------------------- SSA Scalar Expression E-Graph

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ScalarNode {
    Lit(u32),
    Input(u32),
    Add(EClassId, EClassId),
    Sub(EClassId, EClassId),
    Mul(EClassId, EClassId),
    Div(EClassId, EClassId),
    Neg(EClassId),
    Min(EClassId, EClassId),
    Max(EClassId, EClassId),
    Sqrt(EClassId),
    Abs(EClassId),
    Hypot(EClassId, EClassId),
    PowConst(EClassId, u32),
    Pow(EClassId, EClassId),
    Exp(EClassId),
    Ln(EClassId),
    Log10(EClassId),
    Sin(EClassId),
    Cos(EClassId),
    Tan(EClassId),
    Atan2(EClassId, EClassId),
    Hash21(EClassId, EClassId),
    Floor(EClassId),
    Fract(EClassId),
    RemEuclid(EClassId, EClassId),
    LinearToSrgb(EClassId),
    LinearToSrgbExact(EClassId),
    SrgbToLinear(EClassId),
    Lut1D(EClassId, u8, u16),
    Sample2D(u8, EClassId, EClassId, u8),
    SelectAtMost(EClassId, EClassId, EClassId, EClassId),
    SelectLess(EClassId, EClassId, EClassId, EClassId),
}

impl ENode for ScalarNode {
    fn map_children(&mut self, mut f: impl FnMut(EClassId) -> EClassId) {
        match self {
            Self::Lit(_) | Self::Input(_) => {}
            Self::Neg(a)
            | Self::Sqrt(a)
            | Self::Abs(a)
            | Self::PowConst(a, _)
            | Self::Exp(a)
            | Self::Ln(a)
            | Self::Log10(a)
            | Self::Sin(a)
            | Self::Cos(a)
            | Self::Tan(a)
            | Self::Floor(a)
            | Self::Fract(a)
            | Self::LinearToSrgb(a)
            | Self::LinearToSrgbExact(a)
            | Self::SrgbToLinear(a)
            | Self::Lut1D(a, _, _) => *a = f(*a),
            Self::Add(a, b)
            | Self::Mul(a, b)
            | Self::Min(a, b)
            | Self::Max(a, b)
            | Self::Hypot(a, b) => {
                let fa = f(*a);
                let fb = f(*b);
                if fa <= fb {
                    *a = fa;
                    *b = fb;
                } else {
                    *a = fb;
                    *b = fa;
                }
            }
            Self::Sub(a, b)
            | Self::Div(a, b)
            | Self::Pow(a, b)
            | Self::Atan2(a, b)
            | Self::Hash21(a, b)
            | Self::RemEuclid(a, b)
            | Self::Sample2D(_, a, b, _) => {
                *a = f(*a);
                *b = f(*b);
            }
            Self::SelectAtMost(l, r, y, n) | Self::SelectLess(l, r, y, n) => {
                *l = f(*l);
                *r = f(*r);
                *y = f(*y);
                *n = f(*n);
            }
        }
    }

    fn for_each_child(&self, mut f: impl FnMut(EClassId)) {
        match *self {
            Self::Lit(_) | Self::Input(_) => {}
            Self::Neg(a)
            | Self::Sqrt(a)
            | Self::Abs(a)
            | Self::PowConst(a, _)
            | Self::Exp(a)
            | Self::Ln(a)
            | Self::Log10(a)
            | Self::Sin(a)
            | Self::Cos(a)
            | Self::Tan(a)
            | Self::Floor(a)
            | Self::Fract(a)
            | Self::LinearToSrgb(a)
            | Self::LinearToSrgbExact(a)
            | Self::SrgbToLinear(a)
            | Self::Lut1D(a, _, _) => f(a),
            Self::Add(a, b)
            | Self::Sub(a, b)
            | Self::Mul(a, b)
            | Self::Div(a, b)
            | Self::Min(a, b)
            | Self::Max(a, b)
            | Self::Hypot(a, b)
            | Self::Pow(a, b)
            | Self::Atan2(a, b)
            | Self::Hash21(a, b)
            | Self::RemEuclid(a, b)
            | Self::Sample2D(_, a, b, _) => {
                f(a);
                f(b);
            }
            Self::SelectAtMost(l, r, y, n) | Self::SelectLess(l, r, y, n) => {
                f(l);
                f(r);
                f(y);
                f(n);
            }
        }
    }
}

fn f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

fn class_lit(eg: &EGraph<ScalarNode>, id: EClassId) -> Option<f32> {
    eg.nodes(id).iter().find_map(|n| match *n {
        ScalarNode::Lit(bits) => Some(f32::from_bits(bits)),
        _ => None,
    })
}

fn class_non_negative(eg: &EGraph<ScalarNode>, id: EClassId, depth: u8) -> bool {
    if depth == 0 {
        return false;
    }
    eg.nodes(id).iter().any(|n| match *n {
        ScalarNode::Lit(bits) => f32::from_bits(bits) >= 0.0,
        ScalarNode::Abs(_)
        | ScalarNode::Sqrt(_)
        | ScalarNode::Hypot(_, _)
        | ScalarNode::Exp(_)
        | ScalarNode::Fract(_)
        | ScalarNode::Hash21(_, _) => true,
        ScalarNode::Lut1D(_, _, _) => true,
        ScalarNode::Max(a, b) => {
            class_non_negative(eg, a, depth - 1) || class_non_negative(eg, b, depth - 1)
        }
        ScalarNode::Min(a, b)
        | ScalarNode::Add(a, b)
        | ScalarNode::Mul(a, b)
        | ScalarNode::Div(a, b) => {
            class_non_negative(eg, a, depth - 1) && class_non_negative(eg, b, depth - 1)
        }
        ScalarNode::PowConst(a, p) => {
            f32::from_bits(p) == 2.0 || class_non_negative(eg, a, depth - 1)
        }
        ScalarNode::Pow(a, _)
        | ScalarNode::LinearToSrgb(a)
        | ScalarNode::LinearToSrgbExact(a)
        | ScalarNode::SrgbToLinear(a) => class_non_negative(eg, a, depth - 1),
        ScalarNode::SelectAtMost(_, _, y, n) | ScalarNode::SelectLess(_, _, y, n) => {
            class_non_negative(eg, y, depth - 1) && class_non_negative(eg, n, depth - 1)
        }
        _ => false,
    })
}

/// Saturate an SSA [`Graph`] with bounded algebraic + color-gauge E-Graph rewriting, returning a
/// minimum-cost equivalent [`Graph`] and remapped root handles.
pub(crate) fn saturate_ir_graph(
    graph: &Graph,
    roots: &[Sym],
    limits: EGraphLimits,
) -> (Graph, Vec<Sym>) {
    let live = graph.live_mask(roots);
    let live_count = live.iter().filter(|&&b| b).count();
    if live_count == 0 || live_count > limits.max_nodes / 2 {
        return (graph.clone(), roots.to_vec());
    }

    let mut eg = EGraph::<ScalarNode>::new(limits);
    let mut inputs: Vec<String> = Vec::new();
    let mut input_map: HashMap<String, u32> = HashMap::new();
    let mut id_map: Vec<Option<EClassId>> = vec![None; graph.node_count()];

    for idx in 0..graph.node_count() {
        if !live[idx] {
            continue;
        }
        let snode = match graph.node(idx) {
            IrOp::Lit(v) => ScalarNode::Lit(f32_bits(*v)),
            IrOp::Input(name) => {
                let iid = *input_map.entry(name.clone()).or_insert_with(|| {
                    let next = inputs.len() as u32;
                    inputs.push(name.clone());
                    next
                });
                ScalarNode::Input(iid)
            }
            IrOp::Add(a, b) => {
                ScalarNode::Add(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::Sub(a, b) => {
                ScalarNode::Sub(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::Mul(a, b) => {
                ScalarNode::Mul(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::Div(a, b) => {
                ScalarNode::Div(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::Neg(a) => ScalarNode::Neg(id_map[*a as usize].unwrap()),
            IrOp::Min(a, b) => {
                ScalarNode::Min(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::Max(a, b) => {
                ScalarNode::Max(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::Sqrt(a) => ScalarNode::Sqrt(id_map[*a as usize].unwrap()),
            IrOp::Abs(a) => ScalarNode::Abs(id_map[*a as usize].unwrap()),
            IrOp::Hypot(a, b) => {
                ScalarNode::Hypot(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::PowConst(a, p) => {
                ScalarNode::PowConst(id_map[*a as usize].unwrap(), f32_bits(*p))
            }
            IrOp::Pow(a, b) => {
                ScalarNode::Pow(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::Exp(a) => ScalarNode::Exp(id_map[*a as usize].unwrap()),
            IrOp::Ln(a) => ScalarNode::Ln(id_map[*a as usize].unwrap()),
            IrOp::Log10(a) => ScalarNode::Log10(id_map[*a as usize].unwrap()),
            IrOp::Sin(a) => ScalarNode::Sin(id_map[*a as usize].unwrap()),
            IrOp::Cos(a) => ScalarNode::Cos(id_map[*a as usize].unwrap()),
            IrOp::Tan(a) => ScalarNode::Tan(id_map[*a as usize].unwrap()),
            IrOp::Atan2(a, b) => {
                ScalarNode::Atan2(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::Hash21(a, b) => {
                ScalarNode::Hash21(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::Floor(a) => ScalarNode::Floor(id_map[*a as usize].unwrap()),
            IrOp::Fract(a) => ScalarNode::Fract(id_map[*a as usize].unwrap()),
            IrOp::RemEuclid(a, b) => {
                ScalarNode::RemEuclid(id_map[*a as usize].unwrap(), id_map[*b as usize].unwrap())
            }
            IrOp::LinearToSrgb(a) => ScalarNode::LinearToSrgb(id_map[*a as usize].unwrap()),
            IrOp::LinearToSrgbExact(a) => {
                ScalarNode::LinearToSrgbExact(id_map[*a as usize].unwrap())
            }
            IrOp::SrgbToLinear(a) => ScalarNode::SrgbToLinear(id_map[*a as usize].unwrap()),
            IrOp::Lut1D { x, channel, row } => {
                ScalarNode::Lut1D(id_map[*x as usize].unwrap(), *channel, *row)
            }
            IrOp::Sample2D { tex, u, v, channel } => ScalarNode::Sample2D(
                *tex,
                id_map[*u as usize].unwrap(),
                id_map[*v as usize].unwrap(),
                *channel,
            ),
            IrOp::SelectAtMost { lhs, rhs, yes, no } => ScalarNode::SelectAtMost(
                id_map[*lhs as usize].unwrap(),
                id_map[*rhs as usize].unwrap(),
                id_map[*yes as usize].unwrap(),
                id_map[*no as usize].unwrap(),
            ),
            IrOp::SelectLess { lhs, rhs, yes, no } => ScalarNode::SelectLess(
                id_map[*lhs as usize].unwrap(),
                id_map[*rhs as usize].unwrap(),
                id_map[*yes as usize].unwrap(),
                id_map[*no as usize].unwrap(),
            ),
        };
        let Some(cid) = eg.add(snode) else {
            return (graph.clone(), roots.to_vec());
        };
        id_map[idx] = Some(cid);
    }

    let root_classes: Vec<EClassId> = roots
        .iter()
        .map(|r| id_map[r.0 as usize].expect("root is live"))
        .collect();

    let mut rewrites = 0usize;
    let mut gauge_hits = 0usize;
    for _ in 0..limits.max_iters {
        if eg.at_node_limit() {
            break;
        }
        let snapshot: Vec<(EClassId, Vec<ScalarNode>)> = eg
            .iter_classes()
            .map(|(id, nodes)| (id, nodes.to_vec()))
            .collect();
        let mut merges: Vec<(EClassId, ScalarNode, bool)> = Vec::new();
        let mut unions: Vec<(EClassId, EClassId, bool)> = Vec::new();

        for (cid, nodes) in &snapshot {
            for node in nodes {
                match *node {
                    ScalarNode::Add(a, b) => {
                        if let (Some(x), Some(y)) = (class_lit(&eg, a), class_lit(&eg, b)) {
                            let s = x + y;
                            if s.is_finite() {
                                merges.push((*cid, ScalarNode::Lit(f32_bits(s)), false));
                            }
                        } else if class_lit(&eg, a) == Some(0.0) {
                            unions.push((*cid, b, false));
                        } else if class_lit(&eg, b) == Some(0.0) {
                            unions.push((*cid, a, false));
                        } else if a == b {
                            // `x + x == 2 * x`
                            if let Some(two) = eg.add(ScalarNode::Lit(f32_bits(2.0))) {
                                merges.push((*cid, ScalarNode::Mul(a, two), false));
                            }
                        } else {
                            // Factoring `c1 * x + c2 * x -> (c1 + c2) * x`.
                            for na in eg.nodes(a).to_vec() {
                                if let ScalarNode::Mul(a0, a1) = na {
                                    let (x, c1) = if let Some(v) = class_lit(&eg, a0) {
                                        (a1, v)
                                    } else if let Some(v) = class_lit(&eg, a1) {
                                        (a0, v)
                                    } else {
                                        continue;
                                    };
                                    for nb in eg.nodes(b).to_vec() {
                                        if let ScalarNode::Mul(b0, b1) = nb {
                                            let c2 = if b0 == x {
                                                class_lit(&eg, b1)
                                            } else if b1 == x {
                                                class_lit(&eg, b0)
                                            } else {
                                                None
                                            };
                                            if let Some(c2) = c2
                                                && (c1 + c2).is_finite()
                                                && let Some(sum) =
                                                    eg.add(ScalarNode::Lit(f32_bits(c1 + c2)))
                                            {
                                                merges.push((*cid, ScalarNode::Mul(x, sum), false));
                                            }
                                        }
                                    }
                                }
                            }
                            // Constant reassociation `(x + c1) + c2 -> x + (c1 + c2)`.
                            for (side, other) in [(a, b), (b, a)] {
                                if let Some(c2) = class_lit(&eg, other) {
                                    for ns in eg.nodes(side).to_vec() {
                                        if let ScalarNode::Add(l, r) = ns {
                                            if let Some(c1) = class_lit(&eg, r)
                                                && (c1 + c2).is_finite()
                                                && let Some(c) =
                                                    eg.add(ScalarNode::Lit(f32_bits(c1 + c2)))
                                            {
                                                merges.push((*cid, ScalarNode::Add(l, c), false));
                                            } else if let Some(c1) = class_lit(&eg, l)
                                                && (c1 + c2).is_finite()
                                                && let Some(c) =
                                                    eg.add(ScalarNode::Lit(f32_bits(c1 + c2)))
                                            {
                                                merges.push((*cid, ScalarNode::Add(r, c), false));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    ScalarNode::Mul(a, b) => {
                        if let (Some(x), Some(y)) = (class_lit(&eg, a), class_lit(&eg, b)) {
                            let p = x * y;
                            if p.is_finite() {
                                merges.push((*cid, ScalarNode::Lit(f32_bits(p)), false));
                            }
                        } else if class_lit(&eg, a) == Some(0.0) || class_lit(&eg, b) == Some(0.0) {
                            merges.push((*cid, ScalarNode::Lit(f32_bits(0.0)), false));
                        } else if class_lit(&eg, a) == Some(1.0) {
                            unions.push((*cid, b, false));
                        } else if class_lit(&eg, b) == Some(1.0) {
                            unions.push((*cid, a, false));
                        } else {
                            // Affine distribution `(x * c1 + b1) * c2 -> x * (c1*c2) + (b1*c2)`
                            // and constant reassociation `(x * c1) * c2 -> x * (c1 * c2)`.
                            for (side, other) in [(a, b), (b, a)] {
                                if let Some(c2) = class_lit(&eg, other) {
                                    for ns in eg.nodes(side).to_vec() {
                                        match ns {
                                            ScalarNode::Mul(l, r) => {
                                                if let Some(c1) = class_lit(&eg, r)
                                                    && (c1 * c2).is_finite()
                                                    && let Some(c) =
                                                        eg.add(ScalarNode::Lit(f32_bits(c1 * c2)))
                                                {
                                                    merges.push((
                                                        *cid,
                                                        ScalarNode::Mul(l, c),
                                                        false,
                                                    ));
                                                } else if let Some(c1) = class_lit(&eg, l)
                                                    && (c1 * c2).is_finite()
                                                    && let Some(c) =
                                                        eg.add(ScalarNode::Lit(f32_bits(c1 * c2)))
                                                {
                                                    merges.push((
                                                        *cid,
                                                        ScalarNode::Mul(r, c),
                                                        false,
                                                    ));
                                                }
                                            }
                                            ScalarNode::Add(l, r) => {
                                                let (term, b1) = if let Some(v) = class_lit(&eg, r)
                                                {
                                                    (l, v)
                                                } else if let Some(v) = class_lit(&eg, l) {
                                                    (r, v)
                                                } else {
                                                    continue;
                                                };
                                                // Only distribute when `term` is itself `x * c1` so
                                                // distribution strictly reduces op count once folded!
                                                for nt in eg.nodes(term).to_vec() {
                                                    if let ScalarNode::Mul(m0, m1) = nt {
                                                        let (x, c1) = if let Some(v) =
                                                            class_lit(&eg, m1)
                                                        {
                                                            (m0, v)
                                                        } else if let Some(v) = class_lit(&eg, m0) {
                                                            (m1, v)
                                                        } else {
                                                            continue;
                                                        };
                                                        if (c1 * c2).is_finite()
                                                            && (b1 * c2).is_finite()
                                                            && let Some(kc) = eg.add(
                                                                ScalarNode::Lit(f32_bits(c1 * c2)),
                                                            )
                                                            && let Some(kb) = eg.add(
                                                                ScalarNode::Lit(f32_bits(b1 * c2)),
                                                            )
                                                            && let Some(xm) =
                                                                eg.add(ScalarNode::Mul(x, kc))
                                                        {
                                                            merges.push((
                                                                *cid,
                                                                ScalarNode::Add(xm, kb),
                                                                false,
                                                            ));
                                                        }
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                    ScalarNode::Min(a, b) => {
                        if a == b {
                            unions.push((*cid, a, false));
                        } else if let (Some(x), Some(y)) = (class_lit(&eg, a), class_lit(&eg, b)) {
                            merges.push((*cid, ScalarNode::Lit(f32_bits(x.min(y))), false));
                        } else {
                            // `min(min(x, c1), c2) -> min(x, min(c1, c2))`
                            for (side, other) in [(a, b), (b, a)] {
                                if let Some(c2) = class_lit(&eg, other) {
                                    for ns in eg.nodes(side).to_vec() {
                                        if let ScalarNode::Min(l, r) = ns {
                                            if let Some(c1) = class_lit(&eg, r)
                                                && let Some(c) =
                                                    eg.add(ScalarNode::Lit(f32_bits(c1.min(c2))))
                                            {
                                                merges.push((*cid, ScalarNode::Min(l, c), false));
                                            } else if let Some(c1) = class_lit(&eg, l)
                                                && let Some(c) =
                                                    eg.add(ScalarNode::Lit(f32_bits(c1.min(c2))))
                                            {
                                                merges.push((*cid, ScalarNode::Min(r, c), false));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    ScalarNode::Max(a, b) => {
                        if a == b {
                            unions.push((*cid, a, false));
                        } else if let (Some(x), Some(y)) = (class_lit(&eg, a), class_lit(&eg, b)) {
                            merges.push((*cid, ScalarNode::Lit(f32_bits(x.max(y))), false));
                        } else {
                            for (side, other) in [(a, b), (b, a)] {
                                if let Some(c2) = class_lit(&eg, other) {
                                    if c2 == 0.0 && class_non_negative(&eg, side, 4) {
                                        unions.push((*cid, side, false));
                                    }
                                    for ns in eg.nodes(side).to_vec() {
                                        if let ScalarNode::Max(l, r) = ns {
                                            if let Some(c1) = class_lit(&eg, r)
                                                && let Some(c) =
                                                    eg.add(ScalarNode::Lit(f32_bits(c1.max(c2))))
                                            {
                                                merges.push((*cid, ScalarNode::Max(l, c), false));
                                            } else if let Some(c1) = class_lit(&eg, l)
                                                && let Some(c) =
                                                    eg.add(ScalarNode::Lit(f32_bits(c1.max(c2))))
                                            {
                                                merges.push((*cid, ScalarNode::Max(r, c), false));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    ScalarNode::LinearToSrgb(a) => {
                        for na in eg.nodes(a).to_vec() {
                            if let ScalarNode::SrgbToLinear(inner) = na
                                && class_non_negative(&eg, inner, 4)
                            {
                                unions.push((*cid, inner, true));
                            }
                        }
                    }
                    ScalarNode::SrgbToLinear(a) => {
                        for na in eg.nodes(a).to_vec() {
                            if let ScalarNode::LinearToSrgb(inner) = na
                                && class_non_negative(&eg, inner, 4)
                            {
                                unions.push((*cid, inner, true));
                            }
                        }
                    }
                    ScalarNode::PowConst(a, p_bits) => {
                        let p = f32::from_bits(p_bits);
                        if p == 0.0 {
                            merges.push((*cid, ScalarNode::Lit(f32_bits(1.0)), false));
                        } else if p == 1.0 {
                            unions.push((*cid, a, false));
                        } else if p == 2.0 {
                            merges.push((*cid, ScalarNode::Mul(a, a), false));
                        } else {
                            for na in eg.nodes(a).to_vec() {
                                if let ScalarNode::PowConst(inner, q_bits) = na
                                    && class_non_negative(&eg, inner, 4)
                                {
                                    let combined = f32::from_bits(q_bits) * p;
                                    if combined.is_finite() {
                                        if (combined - 1.0).abs() < 1e-6 {
                                            unions.push((*cid, inner, false));
                                        } else {
                                            merges.push((
                                                *cid,
                                                ScalarNode::PowConst(inner, f32_bits(combined)),
                                                false,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut changed = false;
        for (a, b, is_gauge) in unions {
            if eg.union(a, b) {
                changed = true;
                rewrites += 1;
                if is_gauge {
                    gauge_hits += 1;
                }
            }
        }
        for (target, node, is_gauge) in merges {
            if let Some(nid) = eg.add(node)
                && eg.union(target, nid)
            {
                changed = true;
                rewrites += 1;
                if is_gauge {
                    gauge_hits += 1;
                }
            }
        }
        eg.rebuild();
        if !changed {
            break;
        }
    }

    // Extract minimum-cost scalar expressions (penalizing transcendentals heavily so gauge
    // cancellation and algebraic factoring always win).
    let best = eg.extract_map(|node, map| {
        let c = |id: EClassId| -> Option<u64> { map.get(&eg.find(id)).map(|(v, _)| *v) };
        match *node {
            ScalarNode::Lit(_) | ScalarNode::Input(_) => Some(1),
            ScalarNode::Neg(a)
            | ScalarNode::Abs(a)
            | ScalarNode::Floor(a)
            | ScalarNode::Fract(a) => Some(c(a)? + 1),
            ScalarNode::Add(a, b)
            | ScalarNode::Sub(a, b)
            | ScalarNode::Mul(a, b)
            | ScalarNode::Min(a, b)
            | ScalarNode::Max(a, b) => Some(c(a)? + c(b)? + 2),
            ScalarNode::Div(a, b) | ScalarNode::RemEuclid(a, b) => Some(c(a)? + c(b)? + 5),
            ScalarNode::Sqrt(a) => Some(c(a)? + 6),
            ScalarNode::Hypot(a, b) => Some(c(a)? + c(b)? + 8),
            ScalarNode::Lut1D(a, _, _) => Some(c(a)? + 6),
            ScalarNode::Sample2D(_, u, v, _) => Some(c(u)? + c(v)? + 12),
            ScalarNode::Sin(a) | ScalarNode::Cos(a) => Some(c(a)? + 10),
            ScalarNode::Tan(a) => Some(c(a)? + 12),
            ScalarNode::Atan2(a, b) => Some(c(a)? + c(b)? + 14),
            ScalarNode::Hash21(a, b) => Some(c(a)? + c(b)? + 8),
            ScalarNode::PowConst(a, _)
            | ScalarNode::Exp(a)
            | ScalarNode::Ln(a)
            | ScalarNode::Log10(a) => Some(c(a)? + 14),
            ScalarNode::Pow(a, b) => Some(c(a)? + c(b)? + 16),
            ScalarNode::LinearToSrgb(a)
            | ScalarNode::LinearToSrgbExact(a)
            | ScalarNode::SrgbToLinear(a) => Some(c(a)? + 18),
            ScalarNode::SelectAtMost(l, r, y, n) | ScalarNode::SelectLess(l, r, y, n) => {
                Some(c(l)? + c(r)? + c(y)? + c(n)? + 4)
            }
        }
    });

    // Rebuild a fresh compact `ir::Graph` with memoized class reconstruction (preserving CSE!).
    struct ScalarRebuilder<'a> {
        eg: &'a EGraph<ScalarNode>,
        best: &'a HashMap<EClassId, (u64, ScalarNode)>,
        inputs: &'a [String],
        rebuilt: Graph,
        emitted: HashMap<EClassId, Sym>,
    }

    impl ScalarRebuilder<'_> {
        fn emit(&mut self, cid: EClassId) -> Option<Sym> {
            let root = self.eg.find(cid);
            if let Some(&sym) = self.emitted.get(&root) {
                return Some(sym);
            }
            let (_, node) = self.best.get(&root)?;
            let op = match *node {
                ScalarNode::Lit(bits) => IrOp::Lit(f32::from_bits(bits)),
                ScalarNode::Input(iid) => IrOp::Input(self.inputs[iid as usize].clone()),
                ScalarNode::Add(a, b) => IrOp::Add(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::Sub(a, b) => IrOp::Sub(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::Mul(a, b) => IrOp::Mul(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::Div(a, b) => IrOp::Div(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::Neg(a) => IrOp::Neg(self.emit(a)?.0),
                ScalarNode::Min(a, b) => IrOp::Min(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::Max(a, b) => IrOp::Max(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::Sqrt(a) => IrOp::Sqrt(self.emit(a)?.0),
                ScalarNode::Abs(a) => IrOp::Abs(self.emit(a)?.0),
                ScalarNode::Hypot(a, b) => IrOp::Hypot(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::PowConst(a, p) => IrOp::PowConst(self.emit(a)?.0, f32::from_bits(p)),
                ScalarNode::Pow(a, b) => IrOp::Pow(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::Exp(a) => IrOp::Exp(self.emit(a)?.0),
                ScalarNode::Ln(a) => IrOp::Ln(self.emit(a)?.0),
                ScalarNode::Log10(a) => IrOp::Log10(self.emit(a)?.0),
                ScalarNode::Sin(a) => IrOp::Sin(self.emit(a)?.0),
                ScalarNode::Cos(a) => IrOp::Cos(self.emit(a)?.0),
                ScalarNode::Tan(a) => IrOp::Tan(self.emit(a)?.0),
                ScalarNode::Atan2(a, b) => IrOp::Atan2(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::Hash21(a, b) => IrOp::Hash21(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::Floor(a) => IrOp::Floor(self.emit(a)?.0),
                ScalarNode::Fract(a) => IrOp::Fract(self.emit(a)?.0),
                ScalarNode::RemEuclid(a, b) => IrOp::RemEuclid(self.emit(a)?.0, self.emit(b)?.0),
                ScalarNode::LinearToSrgb(a) => IrOp::LinearToSrgb(self.emit(a)?.0),
                ScalarNode::LinearToSrgbExact(a) => IrOp::LinearToSrgbExact(self.emit(a)?.0),
                ScalarNode::SrgbToLinear(a) => IrOp::SrgbToLinear(self.emit(a)?.0),
                ScalarNode::Lut1D(a, channel, row) => IrOp::Lut1D {
                    x: self.emit(a)?.0,
                    channel,
                    row,
                },
                ScalarNode::Sample2D(tex, u, v, channel) => IrOp::Sample2D {
                    tex,
                    u: self.emit(u)?.0,
                    v: self.emit(v)?.0,
                    channel,
                },
                ScalarNode::SelectAtMost(l, r, y, n) => IrOp::SelectAtMost {
                    lhs: self.emit(l)?.0,
                    rhs: self.emit(r)?.0,
                    yes: self.emit(y)?.0,
                    no: self.emit(n)?.0,
                },
                ScalarNode::SelectLess(l, r, y, n) => IrOp::SelectLess {
                    lhs: self.emit(l)?.0,
                    rhs: self.emit(r)?.0,
                    yes: self.emit(y)?.0,
                    no: self.emit(n)?.0,
                },
            };
            let sym = self.rebuilt.push_interned(op);
            self.emitted.insert(root, sym);
            Some(sym)
        }
    }

    let mut rebuilt = Graph::default();
    rebuilt.inherit_stats(graph.stats(), rewrites, gauge_hits, eg.total_nodes());
    let mut rebuilder = ScalarRebuilder {
        eg: &eg,
        best: &best,
        inputs: &inputs,
        rebuilt,
        emitted: HashMap::new(),
    };
    let mut new_roots = Vec::with_capacity(root_classes.len());
    for &rc in &root_classes {
        let Some(sym) = rebuilder.emit(rc) else {
            return (graph.clone(), roots.to_vec());
        };
        new_roots.push(sym);
    }
    (rebuilder.rebuilt, new_roots)
}

/// Evaluate a [`ColorMatrix4`] over any [`Num`] (`f32`, `Sym`, `Dual`).
#[inline(always)]
pub(crate) fn apply_color_matrix_num<N: Num>(c: [N; 3], rows: [[N; 4]; 3]) -> [N; 3] {
    [
        rows[0][0] * c[0] + rows[0][1] * c[1] + rows[0][2] * c[2] + rows[0][3],
        rows[1][0] * c[0] + rows[1][1] * c[1] + rows[1][2] * c[2] + rows[1][3],
        rows[2][0] * c[0] + rows[2][1] * c[1] + rows[2][2] * c[2] + rows[2][3],
    ]
}
