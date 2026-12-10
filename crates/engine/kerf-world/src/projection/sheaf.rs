//! Cellular-sheaf exposure and chromatic-gain harmonization over the multi-view visibility cover.
//!
//! Each reference frame $i \in \{0, \dots, M-1\}$ carries an unknown positive multiplicative gain
//! $\exp(g_{i,c})$ in linear light. On every overlapping visible texel $x \in \mathcal{U}_i \cap \mathcal{U}_j$,
//! observations define a log-ratio 1-cochain $d_{ij,c}(x) = \ln y_{i,c}(x) - \ln y_{j,c}(x)$.
//!
//! Solving the anchored sheaf Laplacian $\min_g \sum_{(i,j)} W_{ij} ((g_i - g_j) - \bar{d}_{ij})^2$
//! independently per connected component aligns all overlapping frames to the anchor frame's
//! photometric gauge. In [`ExposureMode::PerChannel`], any frame-channel isolated from the
//! luminance-connected anchor (e.g. overlap strictly on a saturated single-channel patch) falls
//! back to the scalar luminance gain so disconnected channels do not introduce spurious color
//! casts. The remaining edge residual (weighted RMS of $(g_i - g_j) - \bar{d}_{ij}$) measures
//! non-trivial 1-cocycle frustration / loop holonomy.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use super::math::{luma709, weighted_median_sorted, PIVOT_FLOOR};
use kerf_geom::gauge::GaugeConnection;
use kerf_geom::linalg::solve_gepp_dense;

/// How reference-frame exposure / white-balance drift is harmonized across overlaps before fusion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExposureMode {
    /// Assume calibrated frames; apply no multiplicative gain (`gains = [1, 1, 1]`).
    #[default]
    Off,
    /// Fit one scalar exposure multiplier per frame via log-luminance sheaf Laplacian consensus.
    Scalar,
    /// Fit independent RGB channel gain multipliers per frame via log-RGB sheaf Laplacian consensus.
    PerChannel,
}

/// Summary of cellular-sheaf photometric gauge harmonization across reference frames.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SheafHarmonization {
    /// Solved multiplicative gain `[r, g, b]` of each frame. Frames that overlap the anchor
    /// frame, directly or through others, are relative to it; a group of frames that does not
    /// has gains whose geometric mean is `1`. Dividing frame `i`'s linear RGB by `gains[i]`
    /// aligns it into the anchor frame's gauge.
    pub gains: Vec<[f64; 3]>,
    /// Number of pairwise overlapping frame edges `(i, j)` with valid log-ratio observations.
    pub edge_count: usize,
    /// Worst-case connected component count across the solved channel overlap graphs (`1` means
    /// every frame is transitively connected on every solved channel).
    pub component_count: usize,
    /// Weighted RMS 1-cocycle residual in log units (`0.0` when all overlap ratios are an exact
    /// coboundary $\delta^0 g$, strictly positive under cyclic holonomy).
    pub cocycle_rms: f64,
}

impl SheafHarmonization {
    /// Identity harmonization (all gains `[1, 1, 1]`, zero residual).
    pub fn identity(frame_count: usize) -> Self {
        Self {
            gains: vec![[1.0; 3]; frame_count],
            edge_count: 0,
            component_count: frame_count,
            cocycle_rms: 0.0,
        }
    }
}

/// One raw log-ratio sample `(frame_idx, linear_rgb, weight)` observed at a shared surface texel.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OverlapSample {
    pub(crate) frame: usize,
    pub(crate) rgb: [f64; 3],
    pub(crate) weight: f64,
}

type RatioSample = (f64, f64);
type ChannelEdgeBuckets = [Vec<RatioSample>; 3];
type EdgeSampleMap = BTreeMap<(usize, usize), ChannelEdgeBuckets>;
type WeightedEdge = (usize, usize, f64, f64);

const MIN_LINEAR_VALUE: f64 = 0.015;
const MAX_LINEAR_VALUE: f64 = 0.96;
const MIN_GAIN: f64 = 0.25;
const MAX_GAIN: f64 = 4.0;
const EDGE_HUBER_DELTA: f64 = 0.08;
const DENSE_PAIR_LIMIT: usize = 16;
const MAX_SAMPLES_PER_EDGE: usize = 512;

/// Robust scalar location estimate: antisymmetric weighted median + 2 Huber IRLS passes.
///
/// When an edge collected more than `MAX_SAMPLES_PER_EDGE` spatially ordered samples, downsamples
/// uniformly across the entire span (`.div_ceil`) instead of truncating to the top scanlines, and
/// rescales effective weight to preserve relative overlap area across edges.
fn robust_log_ratio(samples: &[RatioSample]) -> (f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    if samples.len() == 1 {
        return samples[0];
    }
    let stride = samples.len().div_ceil(MAX_SAMPLES_PER_EDGE).max(1);
    let mut sub: Vec<RatioSample> = samples.iter().step_by(stride).copied().collect();
    let total_all: f64 = samples.iter().map(|(_, w)| *w).sum();
    let total_sub: f64 = sub.iter().map(|(_, w)| *w).sum();
    if !(total_sub > 1e-15 && total_sub.is_finite() && total_all.is_finite()) {
        return (0.0, 0.0);
    }
    sub.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut est = weighted_median_sorted(&sub, total_sub);
    let mut eff_w = total_sub;
    for _ in 0..2 {
        let mut num = 0.0;
        let mut den = 0.0;
        for &(v, w) in &sub {
            let r = (v - est).abs();
            let h = if r > EDGE_HUBER_DELTA {
                EDGE_HUBER_DELTA / r
            } else {
                1.0
            };
            let ww = w * h;
            num += v * ww;
            den += ww;
        }
        if den > 1e-15 && den.is_finite() {
            est = num / den;
            eff_w = den;
        }
    }
    (est, (eff_w / total_sub) * total_all)
}

/// Emit deterministic undirected frame pairs covering **all** valid `samples` at a shared texel.
///
/// Uses the full clique when `k <= DENSE_PAIR_LIMIT` (16), and a closed circulant ring + strided
/// chord topology ($O(k)$ edges, including wrap-around closure `(k - 1, 0)`) when `k > 16`.
fn visit_texel_pairs(samples: &[OverlapSample], mut f: impl FnMut(OverlapSample, OverlapSample)) {
    let k = samples.len();
    if k < 2 {
        return;
    }
    if k <= DENSE_PAIR_LIMIT {
        for a in 0..k {
            for b in (a + 1)..k {
                f(samples[a], samples[b]);
            }
        }
        return;
    }
    let raw_strides = [1usize, 2, (k / 4).max(3), k / 2];
    let mut strides = [0usize; 4];
    let mut n_strides = 0usize;
    for s in raw_strides {
        if s == 0 || s > k / 2 {
            continue;
        }
        if !strides[..n_strides].contains(&s) {
            strides[n_strides] = s;
            n_strides += 1;
        }
    }
    for &step in &strides[..n_strides] {
        let is_diameter = step * 2 == k;
        for a in 0..k {
            let b = (a + step) % k;
            if is_diameter && a >= b {
                continue;
            }
            f(samples[a], samples[b]);
        }
    }
}

/// Solve the anchored cellular-sheaf exposure Laplacian on a slice of per-texel overlap lists.
///
/// `anchor_frame` (clamped to `0..frame_count`) pins the gauge of its connected component to gain
/// `1.0`. Every connected component is solved independently with weight-normalized diagonal ridge
/// regularization so one singular or tiny-weight component cannot poison the others.
pub(crate) fn solve_sheaf_exposure(
    frame_count: usize,
    texel_overlaps: &[Vec<OverlapSample>],
    mode: ExposureMode,
    anchor_frame: usize,
) -> SheafHarmonization {
    if frame_count <= 1 || mode == ExposureMode::Off || texel_overlaps.is_empty() {
        return SheafHarmonization::identity(frame_count);
    }
    let anchor = anchor_frame.min(frame_count - 1);

    let mut luma_obs: BTreeMap<(usize, usize), Vec<RatioSample>> = BTreeMap::new();
    let mut rgb_obs: EdgeSampleMap = BTreeMap::new();
    let mut valid_luma: Vec<OverlapSample> = Vec::new();
    let mut valid_ch: Vec<OverlapSample> = Vec::new();

    for samples in texel_overlaps {
        valid_luma.clear();
        for &s in samples {
            if s.frame >= frame_count || !(s.weight > 0.0 && s.weight.is_finite()) {
                continue;
            }
            let l = luma709(s.rgb);
            let max_c = s.rgb[0].max(s.rgb[1]).max(s.rgb[2]);
            if l >= MIN_LINEAR_VALUE && max_c <= MAX_LINEAR_VALUE {
                valid_luma.push(s);
            }
        }
        visit_texel_pairs(&valid_luma, |sa, sb| {
            if sa.frame == sb.frame {
                return;
            }
            let (si, sj) = if sa.frame < sb.frame {
                (sa, sb)
            } else {
                (sb, sa)
            };
            let w_pair = (si.weight * sj.weight) / (si.weight + sj.weight);
            if !(w_pair > 1e-15 && w_pair.is_finite()) {
                return;
            }
            let d = (luma709(si.rgb) / luma709(sj.rgb)).ln();
            if d.is_finite() {
                luma_obs
                    .entry((si.frame, sj.frame))
                    .or_default()
                    .push((d, w_pair));
            }
        });

        if mode == ExposureMode::PerChannel {
            for ch in 0..3 {
                valid_ch.clear();
                for &s in samples {
                    if s.frame >= frame_count || !(s.weight > 0.0 && s.weight.is_finite()) {
                        continue;
                    }
                    if (MIN_LINEAR_VALUE..=MAX_LINEAR_VALUE).contains(&s.rgb[ch]) {
                        valid_ch.push(s);
                    }
                }
                visit_texel_pairs(&valid_ch, |sa, sb| {
                    if sa.frame == sb.frame {
                        return;
                    }
                    let (si, sj) = if sa.frame < sb.frame {
                        (sa, sb)
                    } else {
                        (sb, sa)
                    };
                    let w_pair = (si.weight * sj.weight) / (si.weight + sj.weight);
                    if !(w_pair > 1e-15 && w_pair.is_finite()) {
                        return;
                    }
                    let d = (si.rgb[ch] / sj.rgb[ch]).ln();
                    if d.is_finite() {
                        rgb_obs.entry((si.frame, sj.frame)).or_default()[ch].push((d, w_pair));
                    }
                });
            }
        }
    }

    let luma_edges: Vec<WeightedEdge> = luma_obs
        .iter()
        .filter_map(|(&(i, j), bucket)| {
            let (d_bar, w_eff) = robust_log_ratio(bucket);
            (w_eff > 1e-15 && d_bar.is_finite()).then_some((i, j, d_bar, w_eff))
        })
        .collect();

    let log_min = MIN_GAIN.ln();
    let log_max = MAX_GAIN.ln();

    if mode == ExposureMode::Scalar {
        if luma_edges.is_empty() {
            return SheafHarmonization::identity(frame_count);
        }
        let solved = solve_channel_laplacian(frame_count, &luma_edges, anchor);
        let cocycle_rms = edge_rms(&luma_edges, &solved.log_g);
        let gains = solved
            .log_g
            .into_iter()
            .map(|g| [g.clamp(log_min, log_max).exp(); 3])
            .collect();
        return SheafHarmonization {
            gains,
            edge_count: luma_edges.len(),
            component_count: solved.component_count,
            cocycle_rms,
        };
    }

    // PerChannel: solve scalar luma first as the permutation-invariant neutral fallback for
    // disconnected frame-channel components.
    let (luma_fallback, luma_anchored) = if luma_edges.is_empty() {
        let mut anchored = vec![false; frame_count];
        anchored[anchor] = true;
        (vec![0.0; frame_count], anchored)
    } else {
        let ls = solve_channel_laplacian(frame_count, &luma_edges, anchor);
        let anchored = ls.comp_anchor.iter().map(|&ca| ca == anchor).collect();
        (ls.log_g, anchored)
    };

    let mut edges_by_ch: [Vec<WeightedEdge>; 3] = Default::default();
    let mut active_edges = 0usize;
    for ((i, j), buckets) in rgb_obs {
        let mut any = false;
        for ch in 0..3 {
            let (d_bar, w_eff) = robust_log_ratio(&buckets[ch]);
            if w_eff > 1e-15 && d_bar.is_finite() {
                edges_by_ch[ch].push((i, j, d_bar, w_eff));
                any = true;
            }
        }
        if any {
            active_edges += 1;
        }
    }
    if active_edges == 0 {
        return SheafHarmonization::identity(frame_count);
    }

    let mut solved_log = vec![[0.0f64; 3]; frame_count];
    let mut worst_components = 1usize;
    let mut resid_num = 0.0f64;
    let mut resid_den = 0.0f64;

    for (ch, edges) in edges_by_ch.iter().enumerate() {
        if edges.is_empty() {
            worst_components = frame_count;
            for f in 0..frame_count {
                solved_log[f][ch] = luma_fallback[f].clamp(log_min, log_max);
            }
            continue;
        }
        let solved = solve_channel_laplacian(frame_count, edges, anchor);
        worst_components = worst_components.max(solved.component_count);
        for &(i, j, d_bar, w) in edges {
            let r = (solved.log_g[i] - solved.log_g[j]) - d_bar;
            resid_num += w * r * r;
            resid_den += w;
        }
        // For every channel component disconnected from `anchor`, compute the permutation-invariant
        // mean offset aligning its luminance-anchored members to `luma_fallback`. A component
        // with none of those is aligned to the luminance of all its members instead, so that
        // its channels agree with each other where one of them dropped out of an overlap.
        let mut shift_sum = vec![[0.0f64; 2]; frame_count];
        let mut shift_cnt = vec![[0usize; 2]; frame_count];
        for f in 0..frame_count {
            let ca = solved.comp_anchor[f];
            if ca != anchor {
                let to_luma = luma_fallback[f] - solved.log_g[f];
                for slot in [0, 1].into_iter().filter(|&s| s == 1 || luma_anchored[f]) {
                    shift_sum[ca][slot] += to_luma;
                    shift_cnt[ca][slot] += 1;
                }
            }
        }
        for f in 0..frame_count {
            let ca = solved.comp_anchor[f];
            let base_shift = if ca == anchor {
                0.0
            } else if let Some(slot) = (0..2).find(|&s| shift_cnt[ca][s] > 0) {
                shift_sum[ca][slot] / shift_cnt[ca][slot] as f64
            } else {
                0.0
            };
            solved_log[f][ch] = (solved.log_g[f] + base_shift).clamp(log_min, log_max);
        }
    }

    let gains = solved_log
        .into_iter()
        .map(|lg| [lg[0].exp(), lg[1].exp(), lg[2].exp()])
        .collect();
    let cocycle_rms = if resid_den > 1e-15 {
        (resid_num / resid_den).max(0.0).sqrt()
    } else {
        0.0
    };

    SheafHarmonization {
        gains,
        edge_count: active_edges,
        component_count: worst_components,
        cocycle_rms,
    }
}

fn edge_rms(edges: &[WeightedEdge], g: &[f64]) -> f64 {
    let mut num = 0.0f64;
    let mut den = 0.0f64;
    for &(i, j, d_bar, w) in edges {
        let r = (g[i] - g[j]) - d_bar;
        num += w * r * r;
        den += w;
    }
    if den > 1e-15 {
        (num / den).max(0.0).sqrt()
    } else {
        0.0
    }
}

struct ChannelSolution {
    log_g: Vec<f64>,
    component_count: usize,
    comp_anchor: Vec<usize>,
}

/// Solve each connected component independently with weight-normalized diagonal ridge regularization.
fn solve_channel_laplacian(
    n: usize,
    edges: &[WeightedEdge],
    preferred_anchor: usize,
) -> ChannelSolution {
    let mut adj = vec![Vec::<usize>::new(); n];
    for (ei, &(i, j, _, _)) in edges.iter().enumerate() {
        adj[i].push(ei);
        adj[j].push(ei);
    }

    let mut log_g = vec![0.0f64; n];
    let mut comp_anchor = vec![0usize; n];
    let mut seen = vec![false; n];
    let mut component_count = 0usize;
    let mut queue = VecDeque::new();
    let mut free_index = vec![usize::MAX; n];

    for start in 0..n {
        if seen[start] {
            continue;
        }
        component_count += 1;
        let mut nodes = Vec::new();
        let mut comp_min = start;
        let mut has_pref = start == preferred_anchor;
        seen[start] = true;
        queue.push_back(start);
        while let Some(u) = queue.pop_front() {
            nodes.push(u);
            comp_min = comp_min.min(u);
            if u == preferred_anchor {
                has_pref = true;
            }
            for &ei in &adj[u] {
                let (i, j, _, _) = edges[ei];
                let v = if i == u { j } else { i };
                if !seen[v] {
                    seen[v] = true;
                    queue.push_back(v);
                }
            }
        }
        let anchor_node = if has_pref { preferred_anchor } else { comp_min };
        for &u in &nodes {
            comp_anchor[u] = anchor_node;
        }
        if nodes.len() <= 1 {
            continue;
        }

        let mut free_nodes = Vec::with_capacity(nodes.len() - 1);
        for &u in &nodes {
            if u != anchor_node {
                free_index[u] = free_nodes.len();
                free_nodes.push(u);
            }
        }
        let m = free_nodes.len();
        let mut lap = vec![0.0f64; m * m];
        let mut rhs = vec![0.0f64; m];
        let mut w_scale = 0.0f64;

        for &u in &nodes {
            for &ei in &adj[u] {
                let (i, j, d_bar, w) = edges[ei];
                // Visit each undirected edge once.
                if u != i {
                    continue;
                }
                w_scale += w;
                let fi = free_index[i];
                let fj = free_index[j];
                if fi != usize::MAX {
                    lap[fi * m + fi] += w;
                    rhs[fi] += w * d_bar;
                    if fj != usize::MAX {
                        lap[fi * m + fj] -= w;
                    }
                }
                if fj != usize::MAX {
                    lap[fj * m + fj] += w;
                    rhs[fj] -= w * d_bar;
                    if fi != usize::MAX {
                        lap[fj * m + fi] -= w;
                    }
                }
            }
        }

        if w_scale > 0.0 && w_scale.is_finite() {
            let inv_scale = 1.0 / w_scale;
            for v in &mut lap {
                *v *= inv_scale;
            }
            for v in &mut rhs {
                *v *= inv_scale;
            }
            for k in 0..m {
                lap[k * m + k] += 1e-12;
            }
            if let Some(sol) = solve_gepp_dense(lap, rhs, m, PIVOT_FLOOR) {
                for (k, &node) in free_nodes.iter().enumerate() {
                    if sol[k].is_finite() {
                        log_g[node] = sol[k];
                    }
                }
            }
        }
        // Overlaps fix only gain ratios inside a component; the anchor fixes the level of its
        // own. A component without it has no datum, and pinning whichever of its frames happens
        // to be listed first would make its gains depend on the order the frames came in. Its
        // log-gains are centred on zero instead, the level closest to unit gain on every frame:
        // the step [`GaugeConnection`] keeps once the component's common level is taken out.
        if !has_pref {
            let mut level = vec![0.0f64; n];
            for &u in &nodes {
                level[u] = 1.0;
            }
            GaugeConnection::euclidean(n, [level]).project_step(&mut log_g);
        }

        for &u in &free_nodes {
            free_index[u] = usize::MAX;
        }
    }

    ChannelSolution {
        log_g,
        component_count,
        comp_anchor,
    }
}
