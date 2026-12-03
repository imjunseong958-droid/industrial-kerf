// GPU atomic histogram and reduction kernels for automatic color grading and spill detection:
// `color.autolevels`, `color.autocontrast`, `color.autocolor`, `color.shadowhighlight`, and
// `key.advancedspill` (Standard auto-key method) — 100% GPU-resident with zero CPU readback.
// Uses disjoint RW/RO storage groups and workgroup-local atomic privatization (12 KiB LDS) to
// eliminate global atomic contention across both `kerf-gpu-cl` (OpenCL) and Vulkan/Metal/DX12.

struct HistU {
    // x: width or clear_len, y: height, z: mode / kind, w: flags
    a: vec4<u32>,
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: HistU;
@group(0) @binding(1) var tex0: texture_2d<f32>;
@group(0) @binding(2) var tex1: texture_2d<f32>;
@group(0) @binding(3) var tex2: texture_2d<f32>;

@group(1) @binding(0) var<storage, read_write> rw_buf: array<atomic<u32>>;
@group(1) @binding(1) var dst: texture_storage_2d<rgba32float, write>;

@group(2) @binding(0) var<storage, read> ro_buf: array<u32>;

const BINS: u32 = 1024u;
const ALPHA_SCALE: f32 = 64.0;
const EXCESS_SCALE: f32 = 128.0;

fn luma709(c: vec3<f32>) -> f32 {
    return 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
}

fn unpremul(px: vec4<f32>) -> vec3<f32> {
    if px.a > 1e-6 {
        return px.rgb / px.a;
    }
    return vec3(0.0);
}

fn bin_of(v: f32) -> u32 {
    let q = u32(round(clamp(v, 0.0, 1.0) * f32(BINS - 1u)));
    return min(q, BINS - 1u);
}

fn stretch(v: f32, lo: f32, hi: f32) -> f32 {
    return clamp((v - lo) / (hi - lo), 0.0, 1.0);
}

fn clip_points_channel(base: u32, black: f32, white: f32) -> vec2<f32> {
    var total = 0u;
    for (var i = 0u; i < BINS; i++) {
        total += ro_buf[base + i];
    }
    if total == 0u {
        return vec2(0.0, 1.0);
    }
    let total_f = f32(total);
    let b_lim = total_f * black;
    let w_lim = total_f * white;
    var acc = 0u;
    var lo = 0u;
    for (var i = 0u; i < BINS; i++) {
        acc += ro_buf[base + i];
        if f32(acc) > b_lim {
            lo = i;
            break;
        }
    }
    acc = 0u;
    var hi = BINS - 1u;
    for (var rev = 0u; rev < BINS; rev++) {
        let i = BINS - 1u - rev;
        acc += ro_buf[base + i];
        if f32(acc) > w_lim {
            hi = i;
            break;
        }
    }
    let lof = f32(lo) / f32(BINS - 1u);
    let hif = f32(hi) / f32(BINS - 1u);
    if hif - lof < 1e-3 {
        return vec2(0.0, 1.0);
    }
    return vec2(lof, hif);
}

fn clip_points_combined(black: f32, white: f32) -> vec2<f32> {
    var total = 0.0;
    for (var i = 0u; i < BINS; i++) {
        total += f32(ro_buf[i]) + f32(ro_buf[BINS + i]) + f32(ro_buf[2u * BINS + i]);
    }
    if total <= 0.0 {
        return vec2(0.0, 1.0);
    }
    let b_lim = total * black;
    let w_lim = total * white;
    var acc = 0.0;
    var lo = 0u;
    for (var i = 0u; i < BINS; i++) {
        acc += f32(ro_buf[i]) + f32(ro_buf[BINS + i]) + f32(ro_buf[2u * BINS + i]);
        if acc > b_lim {
            lo = i;
            break;
        }
    }
    acc = 0.0;
    var hi = BINS - 1u;
    for (var rev = 0u; rev < BINS; rev++) {
        let i = BINS - 1u - rev;
        acc += f32(ro_buf[i]) + f32(ro_buf[BINS + i]) + f32(ro_buf[2u * BINS + i]);
        if acc > w_lim {
            hi = i;
            break;
        }
    }
    let lof = f32(lo) / f32(BINS - 1u);
    let hif = f32(hi) / f32(BINS - 1u);
    if hif - lof < 1e-3 {
        return vec2(0.0, 1.0);
    }
    return vec2(lof, hif);
}

// 1. Clear `u.a.x` u32 slots in `rw_buf`.
@compute @workgroup_size(64)
fn hist_clear(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= u.a.x {
        return;
    }
    atomicStore(&rw_buf[id.x], 0u);
}

// Workgroup-local privatized histogram (3 * 1024 * 4 = 12 KiB, well under the 16 KiB WebGPU minimum).
var<workgroup> local_hist: array<atomic<u32>, 3072>;

// 2. Accumulate alpha-weighted statistics from encoded kept picture `tex0` into `rw_buf`.
//    u.a.z == 0u: 3x1024 R/G/B histograms (`auto_levels`, `auto_contrast`, `auto_color`).
//    u.a.z == 1u: 1024-bin luminance histogram at offset 0 (`shadow_highlight`).
//    u.a.z == 2u: 3-slot channel excess sum at offset 0..3 (`advanced_spill` Standard).
@compute @workgroup_size(16, 16)
fn hist_accum(
    @builtin(global_invocation_id) id: vec3<u32>,
    @builtin(local_invocation_index) lid: u32,
) {
    let mode = u.a.z;
    let bin_count = select(select(3u, BINS, mode == 1u), 3u * BINS, mode == 0u);
    for (var i = lid; i < bin_count; i += 256u) {
        atomicStore(&local_hist[i], 0u);
    }
    workgroupBarrier();

    if id.x < u.a.x && id.y < u.a.y {
        let px = textureLoad(tex0, vec2<i32>(id.xy), 0);
        if px.a > 1e-4 {
            let c = px.rgb / px.a;
            if mode == 0u {
                let w = max(1u, u32(round(clamp(px.a, 0.0, 1.0) * ALPHA_SCALE)));
                atomicAdd(&local_hist[bin_of(c.r)], w);
                atomicAdd(&local_hist[BINS + bin_of(c.g)], w);
                atomicAdd(&local_hist[2u * BINS + bin_of(c.b)], w);
            } else if mode == 1u {
                let w = max(1u, u32(round(clamp(px.a, 0.0, 1.0) * ALPHA_SCALE)));
                atomicAdd(&local_hist[bin_of(luma709(c))], w);
            } else {
                let ex_r = max(c.r - max(c.g, c.b), 0.0) * clamp(px.a, 0.0, 1.0);
                let ex_g = max(c.g - max(c.r, c.b), 0.0) * clamp(px.a, 0.0, 1.0);
                let ex_b = max(c.b - max(c.r, c.g), 0.0) * clamp(px.a, 0.0, 1.0);
                let ir = u32(round(clamp(ex_r, 0.0, 1.0) * EXCESS_SCALE));
                let ig = u32(round(clamp(ex_g, 0.0, 1.0) * EXCESS_SCALE));
                let ib = u32(round(clamp(ex_b, 0.0, 1.0) * EXCESS_SCALE));
                if ir > 0u { atomicAdd(&local_hist[0u], ir); }
                if ig > 0u { atomicAdd(&local_hist[1u], ig); }
                if ib > 0u { atomicAdd(&local_hist[2u], ib); }
            }
        }
    }
    workgroupBarrier();

    for (var i = lid; i < bin_count; i += 256u) {
        let v = atomicLoad(&local_hist[i]);
        if v > 0u {
            atomicAdd(&rw_buf[i], v);
        }
    }
}

// 3. Single-thread CDF solver for Auto Levels (kind=0), Auto Contrast (kind=1), Auto Color (kind=2).
//    Reads `ro_buf` (3x1024 histogram), writes `[lo0, hi0, lo1, hi1, lo2, hi2, 1.0, 1.0, 1.0]` as u32 bits into `rw_buf`.
@compute @workgroup_size(1)
fn hist_solve_auto(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x != 0u {
        return;
    }
    let kind = u.a.z;
    let black = u.p0.x;
    let white = u.p0.y;
    var r0 = vec2(0.0, 1.0);
    var r1 = vec2(0.0, 1.0);
    var r2 = vec2(0.0, 1.0);
    if kind == 1u {
        let r = clip_points_combined(black, white);
        r0 = r;
        r1 = r;
        r2 = r;
    } else {
        r0 = clip_points_channel(0u, black, white);
        r1 = clip_points_channel(BINS, black, white);
        r2 = clip_points_channel(2u * BINS, black, white);
    }
    atomicStore(&rw_buf[0u], bitcast<u32>(r0.x));
    atomicStore(&rw_buf[1u], bitcast<u32>(r0.y));
    atomicStore(&rw_buf[2u], bitcast<u32>(r1.x));
    atomicStore(&rw_buf[3u], bitcast<u32>(r1.y));
    atomicStore(&rw_buf[4u], bitcast<u32>(r2.x));
    atomicStore(&rw_buf[5u], bitcast<u32>(r2.y));
    let one = bitcast<u32>(1.0);
    atomicStore(&rw_buf[6u], one);
    atomicStore(&rw_buf[7u], one);
    atomicStore(&rw_buf[8u], one);
}

// 4. Accumulate alpha-weighted stretched channel means for `auto_color` with `snapNeutralMidtones`.
//    Reads `tex0` + `ro_buf` (params_buf with lo/hi), privatizes in `local_hist[0..4]`, flushes to `rw_buf[0..4]`.
@compute @workgroup_size(16, 16)
fn auto_midtone_accum(
    @builtin(global_invocation_id) id: vec3<u32>,
    @builtin(local_invocation_index) lid: u32,
) {
    if lid < 4u {
        atomicStore(&local_hist[lid], 0u);
    }
    workgroupBarrier();

    if id.x < u.a.x && id.y < u.a.y {
        let px = textureLoad(tex0, vec2<i32>(id.xy), 0);
        if px.a > 1e-4 {
            let c = px.rgb / px.a;
            let a = clamp(px.a, 0.0, 1.0);
            let sr = stretch(c.r, bitcast<f32>(ro_buf[0u]), bitcast<f32>(ro_buf[1u]));
            let sg = stretch(c.g, bitcast<f32>(ro_buf[2u]), bitcast<f32>(ro_buf[3u]));
            let sb = stretch(c.b, bitcast<f32>(ro_buf[4u]), bitcast<f32>(ro_buf[5u]));
            let wr = u32(round(sr * a * ALPHA_SCALE));
            let wg = u32(round(sg * a * ALPHA_SCALE));
            let wb = u32(round(sb * a * ALPHA_SCALE));
            let wa = max(1u, u32(round(a * ALPHA_SCALE)));
            if wr > 0u { atomicAdd(&local_hist[0u], wr); }
            if wg > 0u { atomicAdd(&local_hist[1u], wg); }
            if wb > 0u { atomicAdd(&local_hist[2u], wb); }
            atomicAdd(&local_hist[3u], wa);
        }
    }
    workgroupBarrier();

    if lid < 4u {
        let v = atomicLoad(&local_hist[lid]);
        if v > 0u {
            atomicAdd(&rw_buf[lid], v);
        }
    }
}

// 5. Single-thread neutral-midtone gamma solver: reads `ro_buf[0..4]`, writes `gam[0..3]` to `rw_buf[6..9]`.
@compute @workgroup_size(1)
fn hist_solve_midtones(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x != 0u {
        return;
    }
    let wa = ro_buf[3u];
    var g = vec3(1.0);
    if wa > 0u {
        let inv = 1.0 / f32(wa);
        let m0 = f32(ro_buf[0u]) * inv;
        let m1 = f32(ro_buf[1u]) * inv;
        let m2 = f32(ro_buf[2u]) * inv;
        let goal = (m0 + m1 + m2) / 3.0;
        if goal > 1e-3 && goal < 0.999 {
            let lt = log(goal);
            if m0 > 1e-3 && m0 < 0.999 { g.x = clamp(lt / log(m0), 0.2, 5.0); }
            if m1 > 1e-3 && m1 < 0.999 { g.y = clamp(lt / log(m1), 0.2, 5.0); }
            if m2 > 1e-3 && m2 < 0.999 { g.z = clamp(lt / log(m2), 0.2, 5.0); }
        }
    }
    atomicStore(&rw_buf[6u], bitcast<u32>(g.x));
    atomicStore(&rw_buf[7u], bitcast<u32>(g.y));
    atomicStore(&rw_buf[8u], bitcast<u32>(g.z));
}

// 6. Apply Auto Levels / Auto Contrast / Auto Color using `ro_buf` (`params_buf`).
@compute @workgroup_size(16, 16)
fn auto_apply(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= u.a.x || id.y >= u.a.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(tex0, p, 0);
    if px.a <= 0.0 {
        textureStore(dst, p, px);
        return;
    }
    let c = px.rgb / px.a;
    let lo0 = bitcast<f32>(ro_buf[0u]);
    let hi0 = bitcast<f32>(ro_buf[1u]);
    let lo1 = bitcast<f32>(ro_buf[2u]);
    let hi1 = bitcast<f32>(ro_buf[3u]);
    let lo2 = bitcast<f32>(ro_buf[4u]);
    let hi2 = bitcast<f32>(ro_buf[5u]);
    let g0 = bitcast<f32>(ro_buf[6u]);
    let g1 = bitcast<f32>(ro_buf[7u]);
    let g2 = bitcast<f32>(ro_buf[8u]);
    let o = vec3(
        pow(stretch(c.r, lo0, hi0), g0),
        pow(stretch(c.g, lo1, hi1), g1),
        pow(stretch(c.b, lo2, hi2), g2),
    );
    let blend = u.p0.x;
    let out_c = o + (c - o) * blend;
    textureStore(dst, p, vec4(out_c * px.a, px.a));
}

// 7. Single-thread solver for Shadow/Highlight (`color2::shadow_highlight`):
//    u.a.z == 0u: compute (s_amt, h_amt, lo0, hi0) into `rw_buf[0..4]`.
//    u.a.z == 1u: compute post-adjust (lo1, hi1) into `rw_buf[4..6]`.
@compute @workgroup_size(1)
fn hist_solve_sh(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x != 0u {
        return;
    }
    let bc = u.p0.z;
    let wc = u.p0.w;
    if u.a.z == 0u {
        var s_amt = u.p0.x;
        var h_amt = u.p0.y;
        if u.a.w != 0u {
            var num = 0.0;
            var den = 0.0;
            for (var i = 0u; i < BINS; i++) {
                let v = f32(ro_buf[i]);
                num += v * f32(i);
                den += v;
            }
            let mean = select(0.5, num / den / f32(BINS - 1u), den > 0.0);
            s_amt = clamp((0.6 - mean) * 1.5, 0.0, 1.0) * 0.8 + 0.1;
            h_amt = clamp((mean - 0.6) * 1.5, 0.0, 1.0) * 0.8;
        }
        var clip0 = vec2(0.0, 1.0);
        if bc > 0.0 || wc > 0.0 {
            clip0 = clip_points_channel(0u, bc, wc);
        }
        atomicStore(&rw_buf[0u], bitcast<u32>(s_amt));
        atomicStore(&rw_buf[1u], bitcast<u32>(h_amt));
        atomicStore(&rw_buf[2u], bitcast<u32>(clip0.x));
        atomicStore(&rw_buf[3u], bitcast<u32>(clip0.y));
    } else {
        let clip1 = clip_points_channel(0u, bc, wc);
        atomicStore(&rw_buf[4u], bitcast<u32>(clip1.x));
        atomicStore(&rw_buf[5u], bitcast<u32>(clip1.y));
    }
}

// 8. Apply Shadow/Highlight tonal recovery (`tex0=encoded`, `tex1=base_s`, `tex2=base_h`, `ro_buf=params`).
//    p0 = [s_tw, h_tw, cc, mc], p1.x = blend.
@compute @workgroup_size(16, 16)
fn sh_apply(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= u.a.x || id.y >= u.a.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(tex0, p, 0);
    if px.a <= 0.0 {
        textureStore(dst, p, px);
        return;
    }
    let c = px.rgb / px.a;
    let s_amt = bitcast<f32>(ro_buf[0u]);
    let h_amt = bitcast<f32>(ro_buf[1u]);
    let s_tw = u.p0.x;
    let h_tw = u.p0.y;
    let cc = u.p0.z;
    let mc = u.p0.w;
    let blend = u.p1.x;
    let bs = textureLoad(tex1, p, 0).r;
    let bh = textureLoad(tex2, p, 0).r;
    let ws_t = clamp(1.0 - bs / s_tw, 0.0, 1.0);
    let wh_t = clamp((bh - (1.0 - h_tw)) / h_tw, 0.0, 1.0);
    let ws = ws_t * ws_t;
    let wh = wh_t * wh_t;
    let gain = (1.0 + s_amt * ws * 2.0) * (1.0 - h_amt * wh * 0.5);
    let l = luma709(c);
    let nl = l * gain;
    let sat = pow(max(gain, 1e-3), cc);
    var o = vec3(nl) + (c - vec3(l)) * sat;
    if mc != 0.0 {
        let shift = (0.5 + (nl - 0.5) * (1.0 + mc)) - nl;
        o += vec3(shift);
    }
    let clamped = max(o, vec3(0.0));
    let out_c = clamped + (c - clamped) * blend;
    textureStore(dst, p, vec4(out_c * px.a, px.a));
}

// 9. Post-adjust Black / White Clip remap for Shadow/Highlight (`ro_buf[2..6] = lo0, hi0, lo1, hi1`).
@compute @workgroup_size(16, 16)
fn sh_clip_apply(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= u.a.x || id.y >= u.a.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(tex0, p, 0);
    if px.a <= 0.0 {
        textureStore(dst, p, px);
        return;
    }
    let lo0 = bitcast<f32>(ro_buf[2u]);
    let hi0 = bitcast<f32>(ro_buf[3u]);
    let lo1 = bitcast<f32>(ro_buf[4u]);
    let hi1 = bitcast<f32>(ro_buf[5u]);
    if (lo0 == lo1 && hi0 == hi1) || hi1 - lo1 <= 1e-3 {
        textureStore(dst, p, px);
        return;
    }
    let c = px.rgb / px.a;
    let k = (hi0 - lo0) / (hi1 - lo1);
    let o = max(vec3(lo0) + (c - vec3(lo1)) * k, vec3(0.0));
    textureStore(dst, p, vec4(o * px.a, px.a));
}

// 10. Advanced Spill Suppressor Standard auto-key apply: reads dominant channel excess `ro_buf[0..3]`.
//     p0 = [amount, range, luma, 0.0].
@compute @workgroup_size(16, 16)
fn spill_auto_apply(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= u.a.x || id.y >= u.a.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(tex0, p, 0);
    if px.a <= 0.0 {
        textureStore(dst, p, px);
        return;
    }
    let ex_r = ro_buf[0u];
    let ex_g = ro_buf[1u];
    let ex_b = ro_buf[2u];
    var key = 0;
    if ex_g >= ex_r && ex_g >= ex_b {
        key = 1;
    } else if ex_b >= ex_r {
        key = 2;
    }
    var c = px.rgb / px.a;
    let one = c[(key + 1) % 3];
    let other = c[(key + 2) % 3];
    let most = max(one, other);
    let limit = most + (0.5 * (one + other) - most) * u.p0.y;
    let taken = max(c[key] - limit, 0.0) * u.p0.x;
    c[key] -= taken;
    let weights = vec3(0.2126, 0.7152, 0.0722);
    c += vec3(taken * weights[key] * u.p0.z);
    textureStore(dst, p, vec4(c * px.a, px.a));
}
