// V-Cycle Geometric Multigrid Poisson PDE solver (`∇²u = f` in `Ω`, `u = g` on `∂Ω ∪ Ω^c`)
// plus tight-RoI GPU `image.clone` and `image.heal` seamless Poisson cloning kernels.
//
// Invariants:
// - Boundary `∂Ω` and exterior `Ω^c` pixels (`mask <= 0.5`) are copied verbatim (0 LSB change).
// - Red-Black Gauss-Seidel updates only pixels matching `((x + y) & 1u) == parity` inside `Ω`.
// - Cell-centered bilinear prolongation `(9, 3, 3, 1) / 16` and its exact variational adjoint
//   4×4 full-weighting restriction `[1, 3, 3, 1] ⊗ [1, 3, 3, 1] / 64` scaled by 4 (`H = 2h`)
//   ensure monotone residual reduction across V-cycles.

struct MgU {
    // a.x: parity (0 or 1 for RB-GS) or rect.x0 (clone/heal)
    // a.y: rect.y0 (clone/heal)
    // a.z: has_rhs (1 = use rhs_tex, 0 = Laplace f=0) or rect.w (clone/heal)
    // a.w: rect.h (clone/heal)
    a: vec4<u32>,
    // p.x: from.x (clone/heal) or omega relaxation factor (default 1.0)
    // p.y: from.y (clone/heal)
    // p.z: opacity (clone/heal)
    // p.w: reserved
    p: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: MgU;
@group(0) @binding(1) var u_tex: texture_2d<f32>;
@group(0) @binding(2) var dst: texture_storage_2d<rgba32float, write>;
@group(0) @binding(3) var rhs_tex: texture_2d<f32>;
@group(0) @binding(4) var mask_tex: texture_2d<f32>;

fn bilinear_clamped_rhs(x: f32, y: f32) -> vec4<f32> {
    let size = vec2<i32>(textureDimensions(rhs_tex));
    let f = clamp(vec2<f32>(x, y) - 0.5, vec2<f32>(0.0), vec2<f32>(size - 1));
    let p0 = vec2<i32>(f);
    let p1 = min(p0 + 1, size - 1);
    let t = f - vec2<f32>(p0);
    let a = textureLoad(rhs_tex, p0, 0);
    let b = textureLoad(rhs_tex, vec2<i32>(p1.x, p0.y), 0);
    let c = textureLoad(rhs_tex, vec2<i32>(p0.x, p1.y), 0);
    let d = textureLoad(rhs_tex, p1, 0);
    let top = a + (b - a) * t.x;
    let bot = c + (d - c) * t.x;
    return top + (bot - top) * t.y;
}

// Red-Black Gauss-Seidel smoother for `Δ_h u = f` in `Ω`, leaving `∂Ω ∪ Ω^c` untouched (0 LSB).
@compute @workgroup_size(16, 16)
fn mg_rb_gs(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let cur = textureLoad(u_tex, p, 0);
    let m = textureLoad(mask_tex, p, 0).x;
    if m <= 0.5 || (((id.x + id.y) & 1u) != u.a.x) {
        textureStore(dst, p, cur);
        return;
    }
    let s = vec2<i32>(size);
    var sum = vec4<f32>(0.0);
    var cnt = 0.0;
    if p.x > 0 {
        sum += textureLoad(u_tex, vec2<i32>(p.x - 1, p.y), 0);
        cnt += 1.0;
    }
    if p.x + 1 < s.x {
        sum += textureLoad(u_tex, vec2<i32>(p.x + 1, p.y), 0);
        cnt += 1.0;
    }
    if p.y > 0 {
        sum += textureLoad(u_tex, vec2<i32>(p.x, p.y - 1), 0);
        cnt += 1.0;
    }
    if p.y + 1 < s.y {
        sum += textureLoad(u_tex, vec2<i32>(p.x, p.y + 1), 0);
        cnt += 1.0;
    }
    var rhs = vec4<f32>(0.0);
    if u.a.z != 0u {
        rhs = textureLoad(rhs_tex, p, 0);
    }
    let next = (sum - rhs) / max(cnt, 1.0);
    textureStore(dst, p, next);
}

// Discrete Poisson residual `r = f - Δ_h u` inside `Ω`, `0` outside `Ω`.
@compute @workgroup_size(16, 16)
fn mg_residual(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let m = textureLoad(mask_tex, p, 0).x;
    if m <= 0.5 {
        textureStore(dst, p, vec4<f32>(0.0));
        return;
    }
    let s = vec2<i32>(size);
    let center = textureLoad(u_tex, p, 0);
    var sum = vec4<f32>(0.0);
    var cnt = 0.0;
    if p.x > 0 {
        sum += textureLoad(u_tex, vec2<i32>(p.x - 1, p.y), 0);
        cnt += 1.0;
    }
    if p.x + 1 < s.x {
        sum += textureLoad(u_tex, vec2<i32>(p.x + 1, p.y), 0);
        cnt += 1.0;
    }
    if p.y > 0 {
        sum += textureLoad(u_tex, vec2<i32>(p.x, p.y - 1), 0);
        cnt += 1.0;
    }
    if p.y + 1 < s.y {
        sum += textureLoad(u_tex, vec2<i32>(p.x, p.y + 1), 0);
        cnt += 1.0;
    }
    var rhs = vec4<f32>(0.0);
    if u.a.z != 0u {
        rhs = textureLoad(rhs_tex, p, 0);
    }
    let lap = sum - center * cnt;
    textureStore(dst, p, rhs - lap);
}

// Coarsen unknown mask `Ω_h -> Ω_{2h}`: a coarse cell is unknown iff all valid fine cells in its
// 2×2 footprint are unknown, preserving strict zero-Dirichlet coarse error boundaries.
@compute @workgroup_size(16, 16)
fn mg_restrict_mask(@builtin(global_invocation_id) id: vec3<u32>) {
    let csize = textureDimensions(dst);
    if id.x >= csize.x || id.y >= csize.y {
        return;
    }
    let fsize = vec2<i32>(textureDimensions(mask_tex));
    let bx = i32(id.x) * 2;
    let by = i32(id.y) * 2;
    var all_in = 1.0;
    for (var dy = 0; dy < 2; dy++) {
        for (var dx = 0; dx < 2; dx++) {
            let fx = bx + dx;
            let fy = by + dy;
            if fx < fsize.x && fy < fsize.y {
                if textureLoad(mask_tex, vec2<i32>(fx, fy), 0).x <= 0.5 {
                    all_in = 0.0;
                }
            }
        }
    }
    textureStore(dst, vec2<i32>(id.xy), vec4<f32>(all_in, 0.0, 0.0, 1.0));
}

// Variational 4×4 full-weighting restriction `[1, 3, 3, 1] ⊗ [1, 3, 3, 1] / 64` (exact transpose
// of cell-centered bilinear prolongation) scaled by 4 (`H = 2h`) for `Δ_{2h} e_{2h} = 4 I_h^{2h} r_h`.
@compute @workgroup_size(16, 16)
fn mg_restrict_rhs(@builtin(global_invocation_id) id: vec3<u32>) {
    let csize = textureDimensions(dst);
    if id.x >= csize.x || id.y >= csize.y {
        return;
    }
    let cp = vec2<i32>(id.xy);
    if textureLoad(mask_tex, cp, 0).x <= 0.5 {
        textureStore(dst, cp, vec4<f32>(0.0));
        return;
    }
    let fsize = vec2<i32>(textureDimensions(u_tex));
    let bx = cp.x * 2 - 1;
    let by = cp.y * 2 - 1;
    var acc = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var j = 0; j < 4; j++) {
        let wy = select(1.0, 3.0, j == 1 || j == 2);
        let fy = by + j;
        if fy < 0 || fy >= fsize.y {
            continue;
        }
        for (var i = 0; i < 4; i++) {
            let wx = select(1.0, 3.0, i == 1 || i == 2);
            let fx = bx + i;
            if fx < 0 || fx >= fsize.x {
                continue;
            }
            let w = wx * wy;
            acc += textureLoad(u_tex, vec2<i32>(fx, fy), 0) * w;
            wsum += w;
        }
    }
    let out = acc * (4.0 / max(wsum, 1.0));
    textureStore(dst, cp, out);
}

// Cell-centered bilinear prolongation & coarse-grid correction: `u_h += I_{2h}^h e_{2h}` inside
// `Ω_h` only; boundary and exterior pixels are copied verbatim (0 LSB invariant).
@compute @workgroup_size(16, 16)
fn mg_prolong_add(@builtin(global_invocation_id) id: vec3<u32>) {
    let fsize = textureDimensions(dst);
    if id.x >= fsize.x || id.y >= fsize.y {
        return;
    }
    let fp = vec2<i32>(id.xy);
    let cur = textureLoad(u_tex, fp, 0);
    if textureLoad(mask_tex, fp, 0).x <= 0.5 {
        textureStore(dst, fp, cur);
        return;
    }
    let csize = vec2<i32>(textureDimensions(rhs_tex));
    // Cell center of fine pixel `fp` in coarse cell-center coordinates is `(fp + 0.5) * 0.5 - 0.5`.
    let cx = (f32(fp.x) + 0.5) * 0.5 - 0.5;
    let cy = (f32(fp.y) + 0.5) * 0.5 - 0.5;
    let x0 = i32(floor(cx));
    let y0 = i32(floor(cy));
    let tx = cx - f32(x0);
    let ty = cy - f32(y0);
    let c00 = textureLoad(rhs_tex, clamp(vec2<i32>(x0, y0), vec2<i32>(0), csize - 1), 0);
    let c10 = textureLoad(rhs_tex, clamp(vec2<i32>(x0 + 1, y0), vec2<i32>(0), csize - 1), 0);
    let c01 = textureLoad(rhs_tex, clamp(vec2<i32>(x0, y0 + 1), vec2<i32>(0), csize - 1), 0);
    let c11 = textureLoad(rhs_tex, clamp(vec2<i32>(x0 + 1, y0 + 1), vec2<i32>(0), csize - 1), 0);
    let top = c00 + (c10 - c00) * tx;
    let bot = c01 + (c11 - c01) * tx;
    let corr = top + (bot - top) * ty;
    textureStore(dst, fp, cur + corr);
}

// Known-weighted 2×2 coarse downsample for fast harmonic FMG warm-start (`u_tex` = values,
// `mask_tex.x > 0.5` = unknown). Outputs coarse value in `dst` (`rhs_tex` unused).
@compute @workgroup_size(16, 16)
fn mg_init_known_down(@builtin(global_invocation_id) id: vec3<u32>) {
    let csize = textureDimensions(dst);
    if id.x >= csize.x || id.y >= csize.y {
        return;
    }
    let fsize = vec2<i32>(textureDimensions(u_tex));
    let bx = i32(id.x) * 2;
    let by = i32(id.y) * 2;
    var acc = vec4<f32>(0.0);
    var cnt = 0.0;
    for (var dy = 0; dy < 2; dy++) {
        for (var dx = 0; dx < 2; dx++) {
            let fx = bx + dx;
            let fy = by + dy;
            if fx < fsize.x && fy < fsize.y {
                if textureLoad(mask_tex, vec2<i32>(fx, fy), 0).x <= 0.5 {
                    acc += textureLoad(u_tex, vec2<i32>(fx, fy), 0);
                    cnt += 1.0;
                }
            }
        }
    }
    let out = select(vec4<f32>(0.0), acc / max(cnt, 1.0), cnt > 0.0);
    textureStore(dst, vec2<i32>(id.xy), out);
}

// Initialize unknown pixels in `u_tex` from coarse solution `rhs_tex` (leaving known pixels 0 LSB).
@compute @workgroup_size(16, 16)
fn mg_init_known_up(@builtin(global_invocation_id) id: vec3<u32>) {
    let fsize = textureDimensions(dst);
    if id.x >= fsize.x || id.y >= fsize.y {
        return;
    }
    let fp = vec2<i32>(id.xy);
    let cur = textureLoad(u_tex, fp, 0);
    if textureLoad(mask_tex, fp, 0).x <= 0.5 {
        textureStore(dst, fp, cur);
        return;
    }
    let csize = vec2<i32>(textureDimensions(rhs_tex));
    let cx = clamp(fp.x / 2, 0, csize.x - 1);
    let cy = clamp(fp.y / 2, 0, csize.y - 1);
    textureStore(dst, fp, textureLoad(rhs_tex, vec2<i32>(cx, cy), 0));
}

// GPU `image.clone`: paints tight stroke rect `(a.x, a.y, a.z, a.w)` from `rhs_tex` shifted by
// `(p.x, p.y)` with coverage in `mask_tex` (rect-local) and opacity `p.z`, copying pixels outside
// the stroke verbatim (0 LSB invariant).
@compute @workgroup_size(16, 16)
fn clone_apply(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let base = textureLoad(u_tex, p, 0);
    let rx0 = i32(u.a.x);
    let ry0 = i32(u.a.y);
    let rw = i32(u.a.z);
    let rh = i32(u.a.w);
    let lx = p.x - rx0;
    let ly = p.y - ry0;
    if lx < 0 || ly < 0 || lx >= rw || ly >= rh {
        textureStore(dst, p, base);
        return;
    }
    let cov = textureLoad(mask_tex, vec2<i32>(lx, ly), 0).x;
    let amount = cov * u.p.z;
    if amount <= 0.0 {
        textureStore(dst, p, base);
        return;
    }
    let src_size = vec2<f32>(textureDimensions(rhs_tex));
    let sx = f32(p.x) + 0.5 + u.p.x;
    let sy = f32(p.y) + 0.5 + u.p.y;
    if sx < 0.0 || sy < 0.0 || sx > src_size.x || sy > src_size.y {
        textureStore(dst, p, base);
        return;
    }
    let sampled = bilinear_clamped_rhs(sx, sy);
    textureStore(dst, p, base + (sampled - base) * amount);
}

// GPU `image.heal` step 1 (rect-local `(rw, rh)`): initialize boundary difference field
// `d = dst - src(x + from)` where `known`, and `0` inside the stroke (`mask.x > 0.5`), writing
// `dst` = difference field. `u_tex` = full dst picture, `rhs_tex` = full src picture,
// `mask_tex` = rect-local `(unknown_flag, coverage, 0, 1)`.
@compute @workgroup_size(16, 16)
fn heal_init_diff(@builtin(global_invocation_id) id: vec3<u32>) {
    let rsize = textureDimensions(dst);
    if id.x >= rsize.x || id.y >= rsize.y {
        return;
    }
    let lp = vec2<i32>(id.xy);
    let m = textureLoad(mask_tex, lp, 0).x;
    if m > 0.5 {
        textureStore(dst, lp, vec4<f32>(0.0));
        return;
    }
    let gx = i32(u.a.x) + lp.x;
    let gy = i32(u.a.y) + lp.y;
    let dst_px = textureLoad(u_tex, vec2<i32>(gx, gy), 0);
    let src_px = bilinear_clamped_rhs(f32(gx) + 0.5 + u.p.x, f32(gy) + 0.5 + u.p.y);
    textureStore(dst, lp, dst_px - src_px);
}

// GPU `image.heal` step 2 (full picture): composite `healed = max(src(x + from) + d, 0)` (alpha
// clamped to `<= 1.0`) over `u_tex` by `coverage * opacity` inside the stroke rect; pixels outside
// the stroke are copied verbatim (0 LSB invariant).
// Bindings: `u_tex` = full dst picture, `rhs_tex` = full src picture, `mask_tex` = solved rect-local
// difference `d` (with coverage packed? No, use a separate pass or pack: actually pass `d` via
// `rhs_tex`? Wait: we have `u_tex`, `rhs_tex`, `mask_tex`! So we pre-bake `healed_rect = max(src + d, 0)`
// into a rect-local texture first (`heal_bake_rect`), then blend onto full picture (`heal_composite`)!).
@compute @workgroup_size(16, 16)
fn heal_bake_rect(@builtin(global_invocation_id) id: vec3<u32>) {
    let rsize = textureDimensions(dst);
    if id.x >= rsize.x || id.y >= rsize.y {
        return;
    }
    let lp = vec2<i32>(id.xy);
    let diff = textureLoad(u_tex, lp, 0);
    let gx = i32(u.a.x) + lp.x;
    let gy = i32(u.a.y) + lp.y;
    let sx = f32(gx) + 0.5 + u.p.x;
    let sy = f32(gy) + 0.5 + u.p.y;
    let src_px = bilinear_clamped_rhs(sx, sy);
    let healed = max(src_px + diff, vec4<f32>(0.0));
    textureStore(dst, lp, vec4<f32>(healed.rgb, min(healed.a, 1.0)));
}

// Composite rect-local `rhs_tex` (`healed_rect`) onto full `u_tex` using rect-local coverage in
// `mask_tex.y` and opacity `p.z`; exterior pixels are copied verbatim (0 LSB invariant).
@compute @workgroup_size(16, 16)
fn heal_composite(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let base = textureLoad(u_tex, p, 0);
    let rx0 = i32(u.a.x);
    let ry0 = i32(u.a.y);
    let rw = i32(u.a.z);
    let rh = i32(u.a.w);
    let lx = p.x - rx0;
    let ly = p.y - ry0;
    if lx < 0 || ly < 0 || lx >= rw || ly >= rh {
        textureStore(dst, p, base);
        return;
    }
    let m = textureLoad(mask_tex, vec2<i32>(lx, ly), 0);
    let amount = m.y * u.p.z;
    if m.x <= 0.5 || amount <= 0.0 {
        textureStore(dst, p, base);
        return;
    }
    let healed = textureLoad(rhs_tex, vec2<i32>(lx, ly), 0);
    textureStore(dst, p, base + (healed - base) * amount);
}

// Paste filled rect-local `rhs_tex` onto full `u_tex` strictly where `mask_tex.x > 0.5` inside
// `[a.x..a.x+a.z, a.y..a.y+a.w]`; all exterior and boundary pixels are copied verbatim (0 LSB).
@compute @workgroup_size(16, 16)
fn mg_paste_rect(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let base = textureLoad(u_tex, p, 0);
    let lx = p.x - i32(u.a.x);
    let ly = p.y - i32(u.a.y);
    if lx < 0 || ly < 0 || lx >= i32(u.a.z) || ly >= i32(u.a.w) {
        textureStore(dst, p, base);
        return;
    }
    if textureLoad(mask_tex, vec2<i32>(lx, ly), 0).x <= 0.5 {
        textureStore(dst, p, base);
        return;
    }
    textureStore(dst, p, textureLoad(rhs_tex, vec2<i32>(lx, ly), 0));
}
