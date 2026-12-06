//! A world's depth, where a picture has none of its own: the holes of a depth map filled
//! from what is around them.
//!
//! The fill is in inverse depth (`1/d`), which is affine on any tilted plane, so a wall seen
//! at an angle is carried across a hole as the wall it is. It is a smooth trend through the
//! valid pixels ([`inverse_depth_trend`]) plus a correction that takes up what the valid
//! pixels differ from it by at the hole's edge and dies away inwards.

/// About how many cells the trend's coarse grid has.
const TREND_CELLS: f64 = 2400.0;

/// How much the trend's bending costs against a cell's distance from its mean.
const TREND_SMOOTHING: f64 = 30.0;

/// A matrix of `f64`, a row after a row.
#[derive(Clone, Debug)]
struct Matrix {
    rows: usize,
    cols: usize,
    at: Vec<f64>,
}

impl Matrix {
    fn zeros(rows: usize, cols: usize) -> Self {
        Self {
            rows,
            cols,
            at: vec![0.0; rows * cols],
        }
    }

    fn get(&self, row: usize, col: usize) -> f64 {
        self.at[row * self.cols + col]
    }

    fn set(&mut self, row: usize, col: usize, value: f64) {
        self.at[row * self.cols + col] = value;
    }

    fn transposed(&self) -> Self {
        let mut out = Self::zeros(self.cols, self.rows);
        for row in 0..self.rows {
            for col in 0..self.cols {
                out.set(col, row, self.get(row, col));
            }
        }
        out
    }

    /// `self · other`.
    fn times(&self, other: &Self) -> Self {
        let mut out = Self::zeros(self.rows, other.cols);
        for row in 0..self.rows {
            for mid in 0..self.cols {
                let left = self.get(row, mid);
                if left == 0.0 {
                    continue;
                }
                let from = &other.at[mid * other.cols..(mid + 1) * other.cols];
                let into = &mut out.at[row * other.cols..(row + 1) * other.cols];
                for (into, from) in into.iter_mut().zip(from) {
                    *into += left * from;
                }
            }
        }
        out
    }

    /// `self · vector`.
    fn times_vector(&self, vector: &[f64]) -> Vec<f64> {
        (0..self.rows)
            .map(|row| {
                self.at[row * self.cols..(row + 1) * self.cols]
                    .iter()
                    .zip(vector)
                    .map(|(a, b)| a * b)
                    .sum()
            })
            .collect()
    }

    fn less(&mut self, other: &Self) {
        for (into, from) in self.at.iter_mut().zip(&other.at) {
            *into -= from;
        }
    }
}

/// `DᵀD` for the `order`-th difference `D` of `n` samples in a row; zero when `n <= order`.
fn difference_gram(n: usize, order: usize) -> Matrix {
    let mut d = Matrix::zeros(n, n);
    for i in 0..n {
        d.set(i, i, 1.0);
    }
    for _ in 0..order {
        let rows = d.rows.saturating_sub(1);
        let mut next = Matrix::zeros(rows, n);
        for row in 0..rows {
            for col in 0..n {
                next.set(row, col, d.get(row + 1, col) - d.get(row, col));
            }
        }
        d = next;
    }
    d.transposed().times(&d)
}

/// `n` choose `k`.
fn choose(n: usize, k: usize) -> f64 {
    (0..k).fold(1.0, |so_far, i| so_far * (n - i) as f64 / (i + 1) as f64)
}

/// The `x` of `a · x = b` for each column of `b`, by elimination with the largest pivot of
/// each column. A column with no pivot to speak of is left as it is, its unknown at zero.
fn solve(mut a: Matrix, mut b: Matrix) -> Matrix {
    let n = a.rows;
    for col in 0..n {
        let pivot = (col..n)
            .max_by(|x, y| a.get(*x, col).abs().total_cmp(&a.get(*y, col).abs()))
            .unwrap_or(col);
        if a.get(pivot, col).abs() < f64::MIN_POSITIVE {
            continue;
        }
        if pivot != col {
            for k in 0..n {
                let held = a.get(col, k);
                a.set(col, k, a.get(pivot, k));
                a.set(pivot, k, held);
            }
            for k in 0..b.cols {
                let held = b.get(col, k);
                b.set(col, k, b.get(pivot, k));
                b.set(pivot, k, held);
            }
        }
        let over = a.get(col, col);
        for row in col + 1..n {
            let factor = a.get(row, col) / over;
            if factor == 0.0 {
                continue;
            }
            for k in col..n {
                a.set(row, k, a.get(row, k) - factor * a.get(col, k));
            }
            for k in 0..b.cols {
                b.set(row, k, b.get(row, k) - factor * b.get(col, k));
            }
        }
    }
    for col in (0..n).rev() {
        let over = a.get(col, col);
        for k in 0..b.cols {
            let mut value = b.get(col, k);
            for later in col + 1..n {
                value -= a.get(col, later) * b.get(later, k);
            }
            b.set(
                col,
                k,
                if over.abs() < f64::MIN_POSITIVE {
                    0.0
                } else {
                    value / over
                },
            );
        }
    }
    b
}

/// The grid `u` that minimises `Σ weight·(u − mean)² + λ·|Dᵏu|²`, `k = order`: a thin-plate
/// smoothing spline of that order with nothing imposed at the grid's edge. `|Dᵏu|²` sums
/// the squares of every `k`-th difference that fits in the grid, the mixed ones with their
/// binomial weights, so a polynomial below degree `k` costs nothing and is what the grid
/// follows where `weight` is zero: flat for `k = 1`, a plane for `k = 2`, a quadric for
/// `k = 3`.
///
/// The system is banded by grid row, so it is solved a row at a time (block `LDLᵀ`).
fn smoothing_spline(mean: &Matrix, weight: &Matrix, order: usize) -> Matrix {
    let (rows, cols) = (weight.rows, weight.cols);
    if cols > rows {
        return smoothing_spline(&mean.transposed(), &weight.transposed(), order).transposed();
    }
    let along: Vec<Matrix> = (0..=order).map(|k| difference_gram(cols, k)).collect();
    let down: Vec<Matrix> = (0..=order).map(|k| difference_gram(rows, k)).collect();
    // band[i][a] couples row i + a to row i.
    let mut band: Vec<Vec<Matrix>> = (0..rows)
        .map(|i| {
            (0..=order.min(rows - 1 - i))
                .map(|a| {
                    let mut block = Matrix::zeros(cols, cols);
                    for k in 0..=order {
                        let scale = TREND_SMOOTHING * choose(order, k) * down[k].get(i + a, i);
                        if scale == 0.0 {
                            continue;
                        }
                        for (into, from) in block.at.iter_mut().zip(&along[order - k].at) {
                            *into += scale * from;
                        }
                    }
                    if a == 0 {
                        for col in 0..cols {
                            let on = block.get(col, col) + weight.get(i, col) + 1e-12;
                            block.set(col, col, on);
                        }
                    }
                    block
                })
                .collect()
        })
        .collect();
    let mut z: Vec<Vec<f64>> = (0..rows)
        .map(|i| {
            (0..cols)
                .map(|col| weight.get(i, col) * mean.get(i, col))
                .collect()
        })
        .collect();
    let mut back: Vec<Vec<Matrix>> = Vec::with_capacity(rows);
    for i in 0..rows {
        let below: Vec<Matrix> = band[i][1..].to_vec();
        // Only the lower half of the system is kept, so the pivot's two halves must agree:
        // left to drift apart by rounding, the difference doubles with every row.
        let mut pivot = band[i][0].clone();
        for row in 0..cols {
            for col in row + 1..cols {
                let even = 0.5 * (pivot.get(row, col) + pivot.get(col, row));
                pivot.set(row, col, even);
                pivot.set(col, row, even);
            }
        }
        let mut right = Matrix::zeros(cols, below.len() * cols + 1);
        for (a, block) in below.iter().enumerate() {
            for row in 0..cols {
                for col in 0..cols {
                    right.set(row, a * cols + col, block.get(col, row));
                }
            }
        }
        for (row, value) in z[i].iter().enumerate() {
            right.set(row, below.len() * cols, *value);
        }
        let solved = solve(pivot, right);
        z[i] = (0..cols)
            .map(|row| solved.get(row, below.len() * cols))
            .collect();
        let steps: Vec<Matrix> = (0..below.len())
            .map(|a| {
                let mut step = Matrix::zeros(cols, cols);
                for row in 0..cols {
                    for col in 0..cols {
                        step.set(row, col, solved.get(row, a * cols + col));
                    }
                }
                step
            })
            .collect();
        for (a, step) in steps.iter().enumerate() {
            let a = a + 1;
            let carried = below[a - 1].times_vector(&z[i]);
            for (into, from) in z[i + a].iter_mut().zip(&carried) {
                *into -= from;
            }
            for c in a..=below.len() {
                let taken = below[c - 1].times(step);
                band[i + a][c - a].less(&taken);
            }
        }
        back.push(steps);
    }
    for i in (0..rows.saturating_sub(1)).rev() {
        for (a, step) in back[i].iter().enumerate() {
            let carried = step.times_vector(&z[i + a + 1]);
            for (into, from) in z[i].iter_mut().zip(&carried) {
                *into -= from;
            }
        }
    }
    let mut out = Matrix::zeros(rows, cols);
    for (row, values) in z.iter().enumerate() {
        out.at[row * cols..(row + 1) * cols].copy_from_slice(values);
    }
    out
}

/// The eigenvalues of the symmetric `a`, `n` by `n`, by Jacobi's rotations.
fn symmetric_eigenvalues(mut a: Vec<f64>, n: usize) -> Vec<f64> {
    for _ in 0..64 {
        let off: f64 = (0..n)
            .flat_map(|p| (p + 1..n).map(move |q| (p, q)))
            .map(|(p, q)| a[p * n + q] * a[p * n + q])
            .sum();
        let on: f64 = (0..n).map(|p| a[p * n + p] * a[p * n + p]).sum();
        if off <= 1e-30 * on.max(f64::MIN_POSITIVE) {
            break;
        }
        for p in 0..n {
            for q in p + 1..n {
                let apq = a[p * n + q];
                if apq == 0.0 {
                    continue;
                }
                let theta = (a[q * n + q] - a[p * n + p]) / (2.0 * apq);
                let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
                let t = if theta == 0.0 { 1.0 } else { t };
                let c = 1.0 / (t * t + 1.0).sqrt();
                let s = t * c;
                for k in 0..n {
                    let (akp, akq) = (a[k * n + p], a[k * n + q]);
                    a[k * n + p] = c * akp - s * akq;
                    a[k * n + q] = s * akp + c * akq;
                }
                for k in 0..n {
                    let (apk, aqk) = (a[p * n + k], a[q * n + k]);
                    a[p * n + k] = c * apk - s * aqk;
                    a[q * n + k] = s * apk + c * aqk;
                }
            }
        }
    }
    (0..n).map(|p| a[p * n + p]).collect()
}

/// Whether values at the `cells` that are set settle every polynomial of `degree` in the
/// two grid coordinates.
fn fixes_polynomial(cells: &[bool], rows: usize, cols: usize, degree: usize) -> bool {
    let exponents: Vec<(i32, i32)> = (0..=degree)
        .flat_map(|i| (0..=degree - i).map(move |j| (i as i32, j as i32)))
        .collect();
    let terms = exponents.len();
    let mut gram = vec![0.0; terms * terms];
    let mut count = 0usize;
    for row in 0..rows {
        for col in 0..cols {
            if !cells[row * cols + col] {
                continue;
            }
            count += 1;
            let y = row as f64 / rows.saturating_sub(1).max(1) as f64 * 2.0 - 1.0;
            let x = col as f64 / cols.saturating_sub(1).max(1) as f64 * 2.0 - 1.0;
            let values: Vec<f64> = exponents
                .iter()
                .map(|(i, j)| x.powi(*i) * y.powi(*j))
                .collect();
            for a in 0..terms {
                for b in 0..terms {
                    gram[a * terms + b] += values[a] * values[b];
                }
            }
        }
    }
    if count < terms {
        return false;
    }
    // The squares of the singular values of the terms at the cells.
    let sizes = symmetric_eigenvalues(gram, terms);
    let most = sizes.iter().copied().fold(0.0, f64::max);
    let least = sizes.iter().copied().fold(f64::INFINITY, f64::min);
    least > 1e-12 * most
}

/// `cells` and every cell that touches one, corners included.
fn grown(cells: &[bool], rows: usize, cols: usize) -> Vec<bool> {
    let mut out = cells.to_vec();
    for row in 0..rows {
        for col in 0..cols {
            if cells[row * cols + col] {
                continue;
            }
            let near = (row.saturating_sub(1)..=(row + 1).min(rows - 1)).any(|r| {
                (col.saturating_sub(1)..=(col + 1).min(cols - 1)).any(|c| cells[r * cols + c])
            });
            out[row * cols + col] = near;
        }
    }
    out
}

/// A smooth field over the whole picture that follows the valid inverse depth at the scale
/// of a coarse grid and carries on across the holes: a smoothing spline through the means
/// of the grid cells that are valid throughout, read back at every pixel.
///
/// The spline's order is chosen by what the data bears out. Order 2 carries a plane into a
/// hole and order 3 a curved surface, which is far closer behind a curved wall and far
/// worse behind a noisy flat one, where it follows curvature that is only noise. So both
/// are first fitted with the data nearest the holes left out, as wide a band of it as the
/// holes are deep, and order 3 is used only where it foretold that band better. Data that
/// fixes no plane gets order 1.
fn inverse_depth_trend(inv_d: &[f64], valid: &[bool], width: usize, height: usize) -> Vec<f64> {
    let (h, w) = (height, width);
    let s = ((h * w) as f64 / TREND_CELLS).sqrt().ceil().max(1.0) as usize;
    let (rows, cols) = (h.div_ceil(s), w.div_ceil(s));
    let mut count = Matrix::zeros(rows, cols);
    let mut total = Matrix::zeros(rows, cols);
    for y in 0..h {
        for x in 0..w {
            if valid[y * w + x] {
                let cell = (y / s) * cols + x / s;
                count.at[cell] += 1.0;
                total.at[cell] += inv_d[y * w + x];
            }
        }
    }
    let mut mean = Matrix::zeros(rows, cols);
    for cell in 0..rows * cols {
        mean.at[cell] = total.at[cell] / count.at[cell].max(1.0);
    }
    // A cell that is partly hole has its mean off its centre, which would tilt the fit, so
    // such cells count only when no cell is whole.
    let whole = (s * s) as f64 - 0.5;
    let mut weight = Matrix::zeros(rows, cols);
    for cell in 0..rows * cols {
        weight.at[cell] = f64::from(u8::from(count.at[cell] >= whole));
    }
    if weight.at.iter().all(|w| *w == 0.0) {
        for cell in 0..rows * cols {
            weight.at[cell] = count.at[cell] / (s * s) as f64;
        }
    }
    let known: Vec<bool> = weight.at.iter().map(|w| *w > 0.0).collect();
    let how_many = |cells: &[bool]| cells.iter().filter(|cell| **cell).count();

    let mut order = 1;
    if fixes_polynomial(&known, rows, cols, 1) {
        order = 2;
        let mut reach = 0;
        let mut seen = known.clone();
        while !seen.iter().all(|cell| *cell) {
            seen = grown(&seen, rows, cols);
            reach += 1;
        }
        let mut held = vec![false; rows * cols];
        let mut near: Vec<bool> = known.iter().map(|cell| !cell).collect();
        for _ in 0..reach {
            near = grown(&near, rows, cols);
            let far = known.iter().zip(&near).filter(|(k, n)| **k && !**n).count();
            if 2 * far < how_many(&known) {
                break;
            }
            held = known.iter().zip(&near).map(|(k, n)| *k && *n).collect();
        }
        let kept: Vec<bool> = known.iter().zip(&held).map(|(k, h)| *k && !*h).collect();
        if how_many(&held) > 0 && fixes_polynomial(&kept, rows, cols, 2) {
            let mut kept_weight = weight.clone();
            for (weight, kept) in kept_weight.at.iter_mut().zip(&kept) {
                if !kept {
                    *weight = 0.0;
                }
            }
            let missed = |order: usize| -> f64 {
                let fitted = smoothing_spline(&mean, &kept_weight, order);
                let squares: f64 = (0..rows * cols)
                    .filter(|cell| held[*cell])
                    .map(|cell| (fitted.at[cell] - mean.at[cell]).powi(2))
                    .sum();
                squares / how_many(&held) as f64
            };
            if missed(3) < missed(2) {
                order = 3;
            }
        }
    }
    let coarse = smoothing_spline(&mean, &weight, order);

    // Bilinear between cell centres, and the same line carried on past the outermost centres.
    let place = |n: usize, cells: usize| -> Vec<(usize, usize, f64)> {
        (0..n)
            .map(|i| {
                let at = (i as f64 + 0.5) / s as f64 - 0.5;
                let last = cells.saturating_sub(2) as f64;
                let low = at.floor().clamp(0.0, last) as usize;
                (low, (low + 1).min(cells - 1), at - low as f64)
            })
            .collect()
    };
    let (ys, xs) = (place(h, rows), place(w, cols));
    let mut trend = vec![0.0; h * w];
    for (y, (y0, y1, fy)) in ys.iter().enumerate() {
        for (x, (x0, x1, fx)) in xs.iter().enumerate() {
            let top = (1.0 - fx) * coarse.get(*y0, *x0) + fx * coarse.get(*y0, *x1);
            let bottom = (1.0 - fx) * coarse.get(*y1, *x0) + fx * coarse.get(*y1, *x1);
            trend[y * w + x] = (1.0 - fy) * top + fy * bottom;
        }
    }
    trend
}

/// Fill the pixels of `depth`, `width` by `height`, that `valid` leaves out, in inverse
/// depth, and return the rest as they came.
///
/// The fill is a smooth trend through the valid pixels plus a correction that takes up what
/// the valid pixels differ from it by at the hole's edge and dies away inwards: `sweeps`
/// averaging sweeps of that difference from zero, which reach about `sqrt(sweeps)` pixels
/// into the hole. Past the picture's edge each sweep reads the line through the two pixels
/// inside it, so a hole that runs off the picture is filled on a slope as well as a hole
/// inside it; a repeated edge pixel would flatten it.
///
/// What it cannot know: anything finer than the trend's grid further than the correction
/// reaches, and any step in depth inside a hole. The result is held within a quarter of the
/// smallest and four times the largest valid inverse depth, since a spline can overshoot.
pub fn fill_depth(
    depth: &[f32],
    valid: &[bool],
    width: usize,
    height: usize,
    sweeps: usize,
) -> Vec<f32> {
    fill_depth_on(depth, valid, width, height, sweeps, None)
}

/// [`fill_depth`], on `trend` in place of the one the valid pixels give.
fn fill_depth_on(
    depth: &[f32],
    valid: &[bool],
    width: usize,
    height: usize,
    sweeps: usize,
    trend: Option<&[f64]>,
) -> Vec<f32> {
    let (h, w) = (height, width);
    assert_eq!(depth.len(), w * h, "a depth for every pixel");
    assert_eq!(valid.len(), w * h, "a mask for every pixel");
    if valid.iter().all(|v| *v) || !valid.iter().any(|v| *v) {
        return depth.to_vec();
    }
    let inv_d: Vec<f64> = depth
        .iter()
        .map(|d| 1.0 / f64::from(*d).max(1e-4))
        .collect();
    let of_valid = || {
        inv_d
            .iter()
            .zip(valid)
            .filter(|(_, v)| **v)
            .map(|(d, _)| *d)
    };
    let lo_inv = of_valid().fold(f64::INFINITY, f64::min) * 0.25;
    let hi_inv = of_valid().fold(f64::NEG_INFINITY, f64::max) * 4.0;
    let made;
    let trend = match trend {
        Some(trend) => trend,
        None => {
            made = inverse_depth_trend(&inv_d, valid, w, h);
            &made
        }
    };

    // The correction with one more pixel all round, swept only over the box the hole lies in.
    let pw = w + 2;
    let mut p = vec![0.0f64; (h + 2) * pw];
    let (mut top, mut bottom, mut left, mut right) = (h, 0, w, 0);
    for y in 0..h {
        for x in 0..w {
            if valid[y * w + x] {
                p[(y + 1) * pw + x + 1] = inv_d[y * w + x] - trend[y * w + x];
            } else {
                top = top.min(y);
                bottom = bottom.max(y + 1);
                left = left.min(x);
                right = right.max(x + 1);
            }
        }
    }
    let mut averaged = vec![0.0f64; (bottom - top) * (right - left)];
    for _ in 0..sweeps {
        for x in 0..pw {
            p[x] = if h > 1 {
                2.0 * p[pw + x] - p[2 * pw + x]
            } else {
                p[pw + x]
            };
            p[(h + 1) * pw + x] = if h > 1 {
                2.0 * p[h * pw + x] - p[(h - 1) * pw + x]
            } else {
                p[h * pw + x]
            };
        }
        for y in 0..h + 2 {
            let row = y * pw;
            p[row] = if w > 1 {
                2.0 * p[row + 1] - p[row + 2]
            } else {
                p[row + 1]
            };
            p[row + w + 1] = if w > 1 {
                2.0 * p[row + w] - p[row + w - 1]
            } else {
                p[row + w]
            };
        }
        for y in top..bottom {
            for x in left..right {
                let at = (y + 1) * pw + x + 1;
                averaged[(y - top) * (right - left) + x - left] =
                    0.25 * (p[at - pw] + p[at + pw] + p[at - 1] + p[at + 1]);
            }
        }
        for y in top..bottom {
            for x in left..right {
                if !valid[y * w + x] {
                    p[(y + 1) * pw + x + 1] = averaged[(y - top) * (right - left) + x - left];
                }
            }
        }
    }
    let mut out = depth.to_vec();
    for y in 0..h {
        for x in 0..w {
            if !valid[y * w + x] {
                let filled = (trend[y * w + x] + p[(y + 1) * pw + x + 1]).clamp(lo_inv, hi_inv);
                out[y * w + x] = (1.0 / filled.max(1e-6)) as f32;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the trend taken away the sweeps have the whole plane to carry, and still give
    /// it back: past the picture's edge they read the line through the two pixels inside
    /// it. A sweep that repeats the edge pixel there flattens the plane at the edge.
    #[test]
    fn the_sweeps_alone_carry_a_plane_across_a_hole_on_the_edge() {
        let (w, h) = (30usize, 24usize);
        let mut depth = vec![0.0f32; w * h];
        let mut exact = vec![0.0f64; w * h];
        let mut valid = vec![true; w * h];
        for y in 0..h {
            for x in 0..w {
                let d = 1.0 / (0.5 + 0.01 * x as f64 - 0.006 * y as f64);
                exact[y * w + x] = d;
                depth[y * w + x] = d as f32;
                valid[y * w + x] = !(x < 4 && (9..15).contains(&y));
            }
        }
        let flat = vec![0.5; w * h];
        let filled = fill_depth_on(&depth, &valid, w, h, 400, Some(&flat));
        let worst = (0..w * h)
            .filter(|at| !valid[*at])
            .map(|at| (f64::from(filled[at]) - exact[at]).abs())
            .fold(0.0, f64::max);
        assert!(worst < 1e-6, "{worst}");
    }
}
