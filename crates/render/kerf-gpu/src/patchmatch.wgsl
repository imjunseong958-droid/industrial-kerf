// Checkerboard `(x + y) mod 2` 2-pass parallel GPU PatchMatch inpainting (`image.fill`).
//
// Invariants:
// - Exterior and boundary pixels (`mask.x <= 0.5`) are copied verbatim in `pm_vote` and
//   `pm_decode_masked` (exact 0 LSB modification outside the hole `Ω`).
// - Deterministic Wang/Murmur integer hash PRNG keyed by `(seed, level, iter, x, y, step)`
//   guarantees bit-identical output on identical inputs.
// - Two-pass checkerboard propagation (`((x + y) & 1u) == parity`) updates all 4 cardinal
//   neighbors with zero data races.

struct PmU {
    // a.x: patch radius `r`
    // a.y: parity (0 or 1) or encode/decode flags
    // a.z: seed
    // a.w: iter_salt (`level * 64 + iter`)
    a: vec4<u32>,
    // p.x: voting similarity sigma^2
    // p.y: has_prev_nnf (1.0 when upsampling NNF from coarser level)
    // p.z: search_radius_max (in pixels)
    // p.w: reserved
    p: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: PmU;
@group(0) @binding(1) var img_tex: texture_2d<f32>;
@group(0) @binding(2) var dst: texture_storage_2d<rgba32float, write>;
@group(0) @binding(3) var nnf_tex: texture_2d<f32>;
@group(0) @binding(4) var mask_tex: texture_2d<f32>;

fn hash_u32(seed: u32, a: u32, b: u32) -> u32 {
    var h = seed * 0x9E3779B9u ^ a * 0x85EBCA6Bu ^ b * 0xC2B2AE35u;
    h = h ^ (h >> 16u);
    h = h * 0x7FEB352Du;
    h = h ^ (h >> 15u);
    h = h * 0x846CA68Bu;
    return h ^ (h >> 16u);
}

fn to_srgb_1(v: f32) -> f32 {
    let x = max(v, 0.0);
    if x <= 0.0031308 {
        return x * 12.92;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn to_linear_1(v: f32) -> f32 {
    let x = max(v, 0.0);
    if x <= 0.04045 {
        return x / 12.92;
    }
    return pow((x + 0.055) / 1.055, 2.4);
}

// Convert linear premultiplied RGBA -> sRGB premultiplied RGBA (matching `kerf-image::effects::encoded`).
@compute @workgroup_size(16, 16)
fn pm_encode_srgb(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(img_tex, p, 0);
    if px.a <= 1e-6 {
        textureStore(dst, p, vec4<f32>(0.0));
        return;
    }
    let inv_a = 1.0 / px.a;
    let out = vec4<f32>(
        to_srgb_1(px.r * inv_a) * px.a,
        to_srgb_1(px.g * inv_a) * px.a,
        to_srgb_1(px.b * inv_a) * px.a,
        px.a,
    );
    textureStore(dst, p, out);
}

// Convert filled sRGB premultiplied pixels (`nnf_tex`) back to linear premultiplied ONLY inside
// the hole (`mask_tex.x > 0.5`), copying original linear pixels (`img_tex`) verbatim outside (0 LSB).
@compute @workgroup_size(16, 16)
fn pm_decode_masked(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let orig = textureLoad(img_tex, p, 0);
    if textureLoad(mask_tex, p, 0).x <= 0.5 {
        textureStore(dst, p, orig);
        return;
    }
    let px = textureLoad(nnf_tex, p, 0);
    if px.a <= 1e-6 {
        textureStore(dst, p, vec4<f32>(0.0));
        return;
    }
    let inv_a = 1.0 / px.a;
    let out = vec4<f32>(
        to_linear_1(px.r * inv_a),
        to_linear_1(px.g * inv_a),
        to_linear_1(px.b * inv_a),
        1.0,
    );
    textureStore(dst, p, out);
}

// Separable horizontal hole dilation by `r = u.a.x`: outputs `(orig_hole, dilated_x, 0, 1)`.
@compute @workgroup_size(16, 16)
fn pm_dilate_h(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let s = vec2<i32>(size);
    let p = vec2<i32>(id.xy);
    let r = i32(u.a.x);
    let orig = textureLoad(mask_tex, p, 0).x;
    var any_hole = 0.0;
    let x0 = max(p.x - r, 0);
    let x1 = min(p.x + r, s.x - 1);
    for (var x = x0; x <= x1; x++) {
        if textureLoad(mask_tex, vec2<i32>(x, p.y), 0).x > 0.5 {
            any_hole = 1.0;
            break;
        }
    }
    textureStore(dst, p, vec4<f32>(orig, any_hole, 0.0, 1.0));
}

// Separable vertical dilation finishing packed PatchMatch mask:
// `.x` = pixel in hole `Ω`
// `.y` = valid source patch center (no hole in `(2r+1)²` AND strictly inside `[r, w-1-r]×[r, h-1-r]`)
// `.z` = active target patch center (overlaps hole `Ω`)
@compute @workgroup_size(16, 16)
fn pm_dilate_v(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let s = vec2<i32>(size);
    let p = vec2<i32>(id.xy);
    let r = i32(u.a.x);
    let orig = textureLoad(mask_tex, p, 0).x;
    var any_hole = 0.0;
    let y0 = max(p.y - r, 0);
    let y1 = min(p.y + r, s.y - 1);
    for (var y = y0; y <= y1; y++) {
        if textureLoad(mask_tex, vec2<i32>(p.x, y), 0).y > 0.5 {
            any_hole = 1.0;
            break;
        }
    }
    let inside_margin = p.x >= r && p.y >= r && p.x < s.x - r && p.y < s.y - r;
    let valid_src = select(0.0, 1.0, inside_margin && any_hole < 0.5);
    textureStore(dst, p, vec4<f32>(orig, valid_src, any_hole, 1.0));
}

// Downsample image (known-weighted) and hole mask (`any_hole` in 2×2) for the PatchMatch pyramid.
// `dst` writes the downsampled image when `u.a.y == 0u`, or downsampled hole mask when `u.a.y == 1u`.
@compute @workgroup_size(16, 16)
fn pm_downsample(@builtin(global_invocation_id) id: vec3<u32>) {
    let csize = textureDimensions(dst);
    if id.x >= csize.x || id.y >= csize.y {
        return;
    }
    let fsize = vec2<i32>(textureDimensions(img_tex));
    let bx = i32(id.x) * 2;
    let by = i32(id.y) * 2;
    var acc_known = vec4<f32>(0.0);
    var n_known = 0.0;
    var acc_all = vec4<f32>(0.0);
    var n_all = 0.0;
    var any_hole = 0.0;
    for (var dy = 0; dy < 2; dy++) {
        for (var dx = 0; dx < 2; dx++) {
            let fx = min(bx + dx, fsize.x - 1);
            let fy = min(by + dy, fsize.y - 1);
            let fp = vec2<i32>(fx, fy);
            let h = textureLoad(mask_tex, fp, 0).x;
            let px = textureLoad(img_tex, fp, 0);
            acc_all += px;
            n_all += 1.0;
            if h > 0.5 {
                any_hole = 1.0;
            } else {
                acc_known += px;
                n_known += 1.0;
            }
        }
    }
    if u.a.y != 0u {
        textureStore(dst, vec2<i32>(id.xy), vec4<f32>(any_hole, 0.0, 0.0, 1.0));
    } else {
        let out = select(acc_all / max(n_all, 1.0), acc_known / max(n_known, 1.0), n_known > 0.0);
        textureStore(dst, vec2<i32>(id.xy), out);
    }
}

fn is_valid_source(s: vec2<i32>, size: vec2<i32>) -> bool {
    if s.x < 0 || s.y < 0 || s.x >= size.x || s.y >= size.y {
        return false;
    }
    return textureLoad(mask_tex, s, 0).y > 0.5;
}

// Normalized squared patch distance between target `tp` and valid source `sp` (radius `r`).
fn patch_ssd(tp: vec2<i32>, sp: vec2<i32>, r: i32, size: vec2<i32>, cap: f32) -> f32 {
    var acc = 0.0;
    var cnt = 0.0;
    let max_n = f32((2 * r + 1) * (2 * r + 1));
    let cap_sum = cap * max_n;
    for (var dy = -r; dy <= r; dy++) {
        let ty = tp.y + dy;
        if ty < 0 || ty >= size.y {
            continue;
        }
        let sy = sp.y + dy;
        for (var dx = -r; dx <= r; dx++) {
            let tx = tp.x + dx;
            if tx < 0 || tx >= size.x {
                continue;
            }
            let a = textureLoad(img_tex, vec2<i32>(tx, ty), 0);
            let b = textureLoad(img_tex, vec2<i32>(sp.x + dx, sy), 0);
            let d = a - b;
            acc += dot(d, d);
            cnt += 1.0;
        }
        if acc > cap_sum {
            return cap + 1.0;
        }
    }
    return acc / max(cnt, 1.0);
}

// Initialize NNF at current level: upsamples coarse NNF (`nnf_tex`) when `u.p.y > 0.5`, and fills
// any invalid/missing entries via deterministic hash-PRNG random trials + strided valid scan.
@compute @workgroup_size(16, 16)
fn pm_init_nnf(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let s = vec2<i32>(size);
    let p = vec2<i32>(id.xy);
    let m = textureLoad(mask_tex, p, 0);
    if m.z <= 0.5 {
        // Inactive pixel: identity NNF.
        textureStore(dst, p, vec4<f32>(f32(p.x), f32(p.y), 0.0, m.y));
        return;
    }
    let r = i32(u.a.x);
    var best_s = vec2<i32>(-1, -1);
    var best_d = 1e30;

    if u.p.y > 0.5 {
        let csize = vec2<i32>(textureDimensions(nnf_tex));
        let cp = clamp(p / 2, vec2<i32>(0), csize - 1);
        let prev = textureLoad(nnf_tex, cp, 0);
        if prev.w > 0.5 {
            let cand = vec2<i32>(i32(round(prev.x)) * 2 + (p.x & 1), i32(round(prev.y)) * 2 + (p.y & 1));
            if is_valid_source(cand, s) {
                best_s = cand;
                best_d = patch_ssd(p, cand, r, s, best_d);
            }
        }
    }

    let span_x = max(1, s.x - 2 * r);
    let span_y = max(1, s.y - 2 * r);
    let salt = u.a.w * 7919u;
    for (var k = 0u; k < 24u; k++) {
        let h1 = hash_u32(u.a.z ^ salt, id.x * 31u + k, id.y * 17u + 3u);
        let h2 = hash_u32(u.a.z ^ salt ^ 0x517CC1B7u, id.y * 37u + k, id.x * 13u + 7u);
        let cx = r + i32(h1 % u32(span_x));
        let cy = r + i32(h2 % u32(span_y));
        let cand = vec2<i32>(cx, cy);
        if is_valid_source(cand, s) {
            let d = patch_ssd(p, cand, r, s, best_d);
            if d < best_d {
                best_d = d;
                best_s = cand;
            }
        }
    }

    // Deterministic fallback scan across a coarse 16×16 grid if random draws all hit the hole.
    if best_s.x < 0 {
        let step_x = max(1, span_x / 16);
        let step_y = max(1, span_y / 16);
        for (var gy = r; gy < s.y - r; gy += step_y) {
            for (var gx = r; gx < s.x - r; gx += step_x) {
                let cand = vec2<i32>(gx, gy);
                if is_valid_source(cand, s) {
                    let d = patch_ssd(p, cand, r, s, best_d);
                    if d < best_d {
                        best_d = d;
                        best_s = cand;
                    }
                }
            }
        }
    }

    let ok = select(0.0, 1.0, best_s.x >= 0);
    textureStore(dst, p, vec4<f32>(f32(best_s.x), f32(best_s.y), best_d, ok));
}

// Checkerboard `(x + y) mod 2` parallel PatchMatch propagation + exponential random search.
// Reads `nnf_tex`, writes `dst`; only active threads with `((x + y) & 1u) == u.a.y` update.
@compute @workgroup_size(16, 16)
fn pm_step(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let s = vec2<i32>(size);
    let p = vec2<i32>(id.xy);
    let cur = textureLoad(nnf_tex, p, 0);
    let m = textureLoad(mask_tex, p, 0);
    if m.z <= 0.5 || (((id.x + id.y) & 1u) != u.a.y) {
        textureStore(dst, p, cur);
        return;
    }

    let r = i32(u.a.x);
    var best_s = vec2<i32>(i32(round(cur.x)), i32(round(cur.y)));
    var best_d = cur.z;
    var ok = cur.w > 0.5;
    if ok && is_valid_source(best_s, s) {
        best_d = patch_ssd(p, best_s, r, s, 1e30);
    } else {
        ok = false;
        best_d = 1e30;
    }

    // 4-neighbor opposite-parity propagation (race-free checkerboard parallelism).
    let offsets = array<vec2<i32>, 4>(
        vec2<i32>(-1, 0),
        vec2<i32>(1, 0),
        vec2<i32>(0, -1),
        vec2<i32>(0, 1),
    );
    for (var ni = 0; ni < 4; ni++) {
        let np = p + offsets[ni];
        if np.x < 0 || np.y < 0 || np.x >= s.x || np.y >= s.y {
            continue;
        }
        let n_nnf = textureLoad(nnf_tex, np, 0);
        if n_nnf.w <= 0.5 {
            continue;
        }
        // Shift neighbor's source match back to `p`: `src(p) = src(p + off) - off`.
        let cand = vec2<i32>(i32(round(n_nnf.x)), i32(round(n_nnf.y))) - offsets[ni];
        if is_valid_source(cand, s) {
            let d = patch_ssd(p, cand, r, s, best_d);
            if d < best_d {
                best_d = d;
                best_s = cand;
                ok = true;
            }
        }
    }

    // Exponentially decaying deterministic random search windows `R_k = R_max * 0.5^k`.
    if ok {
        var rad = u.p.z;
        for (var step = 0u; step < 10u; step++) {
            if rad < 1.0 {
                break;
            }
            let h1 = hash_u32(u.a.z ^ (u.a.w * 2654435761u + step * 97u), id.x, id.y);
            let h2 = hash_u32(u.a.z ^ (u.a.w * 2246822519u + step * 53u), id.y, id.x);
            let fx = (f32(h1 & 0xFFFFu) / 32767.5) - 1.0;
            let fy = (f32(h2 & 0xFFFFu) / 32767.5) - 1.0;
            let cand = best_s + vec2<i32>(i32(round(fx * rad)), i32(round(fy * rad)));
            if is_valid_source(cand, s) {
                let d = patch_ssd(p, cand, r, s, best_d);
                if d < best_d {
                    best_d = d;
                    best_s = cand;
                }
            }
            rad *= 0.5;
        }
    }

    textureStore(dst, p, vec4<f32>(f32(best_s.x), f32(best_s.y), best_d, select(0.0, 1.0, ok)));
}

// Weighted patch voting: reconstructs ONLY hole pixels (`mask_tex.x > 0.5`) from overlapping
// active patches; exterior and boundary pixels are copied verbatim from `img_tex` (0 LSB).
@compute @workgroup_size(16, 16)
fn pm_vote(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let s = vec2<i32>(size);
    let p = vec2<i32>(id.xy);
    let orig = textureLoad(img_tex, p, 0);
    if textureLoad(mask_tex, p, 0).x <= 0.5 {
        textureStore(dst, p, orig);
        return;
    }
    let r = i32(u.a.x);
    let inv_2sig2 = 1.0 / max(2.0 * u.p.x, 1e-4);
    var acc = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var dy = -r; dy <= r; dy++) {
        let cy = p.y + dy;
        if cy < 0 || cy >= s.y {
            continue;
        }
        for (var dx = -r; dx <= r; dx++) {
            let cx = p.x + dx;
            if cx < 0 || cx >= s.x {
                continue;
            }
            let nnf = textureLoad(nnf_tex, vec2<i32>(cx, cy), 0);
            if nnf.w <= 0.5 {
                continue;
            }
            let sp = vec2<i32>(i32(round(nnf.x)) - dx, i32(round(nnf.y)) - dy);
            if sp.x < 0 || sp.y < 0 || sp.x >= s.x || sp.y >= s.y {
                continue;
            }
            let w = exp(-min(nnf.z * inv_2sig2, 20.0));
            acc += textureLoad(img_tex, sp, 0) * w;
            wsum += w;
        }
    }
    let out = select(orig, acc / max(wsum, 1e-8), wsum > 1e-8);
    textureStore(dst, p, out);
}
