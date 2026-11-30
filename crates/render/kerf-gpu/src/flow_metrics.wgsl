// GPU AI-Take temporal flicker energy (`E_flicker` via occlusion-masked optical flow warping)
// and Chamfer Distance-Transform edge alignment (`E_chamfer` via Sobel + Jump-Flood EDT).

struct MetricsU {
    // a.x: JFA step size (jfa_edge_step)
    // a.y: reserved
    // a.z: reserved
    // a.w: reserved
    a: vec4<u32>,
    // p.x: edge threshold (sobel_edges) or occlusion fb threshold (flicker_map)
    // p.y, p.z, p.w: reserved
    p: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: MetricsU;
@group(0) @binding(1) var tex_a: texture_2d<f32>;
@group(0) @binding(2) var tex_b: texture_2d<f32>;
@group(0) @binding(3) var tex_c: texture_2d<f32>;
@group(0) @binding(4) var dst: texture_storage_2d<rgba32float, write>;

fn sample_clamped_a(x: f32, y: f32) -> vec4<f32> {
    let s = vec2<i32>(textureDimensions(tex_a));
    let f = clamp(vec2<f32>(x, y) - 0.5, vec2<f32>(0.0), vec2<f32>(s - 1));
    let p0 = vec2<i32>(f);
    let p1 = min(p0 + 1, s - 1);
    let t = f - vec2<f32>(p0);
    let a = textureLoad(tex_a, p0, 0);
    let b = textureLoad(tex_a, vec2<i32>(p1.x, p0.y), 0);
    let c = textureLoad(tex_a, vec2<i32>(p0.x, p1.y), 0);
    let d = textureLoad(tex_a, p1, 0);
    let top = a + (b - a) * t.x;
    let bot = c + (d - c) * t.x;
    return top + (bot - top) * t.y;
}

fn sample_clamped_c(x: f32, y: f32) -> vec4<f32> {
    let s = vec2<i32>(textureDimensions(tex_c));
    let f = clamp(vec2<f32>(x, y) - 0.5, vec2<f32>(0.0), vec2<f32>(s - 1));
    let p0 = vec2<i32>(f);
    let p1 = min(p0 + 1, s - 1);
    let t = f - vec2<f32>(p0);
    let a = textureLoad(tex_c, p0, 0);
    let b = textureLoad(tex_c, vec2<i32>(p1.x, p0.y), 0);
    let c = textureLoad(tex_c, vec2<i32>(p0.x, p1.y), 0);
    let d = textureLoad(tex_c, p1, 0);
    let top = a + (b - a) * t.x;
    let bot = c + (d - c) * t.x;
    return top + (bot - top) * t.y;
}

// Photometric flow flicker map at working resolution:
// `tex_a` = dual luma `(.x = luma_prev, .y = luma_next)` from `dual_pyramid[0]`
// `tex_c` = `dual_flow` `(.xy = f01, .zw = f10)` from `dense_dual_flow`
// Outputs `vec4(photo_err, valid_flag, fb_err, 1.0)`.
@compute @workgroup_size(16, 16)
fn flicker_map(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let luma0 = textureLoad(tex_a, p, 0).x;
    let flow = textureLoad(tex_c, p, 0);
    let f01 = flow.xy;
    let q = vec2<f32>(f32(p.x) + 0.5 + f01.x, f32(p.y) + 0.5 + f01.y);
    let fs = vec2<f32>(size);
    if q.x < 1.0 || q.y < 1.0 || q.x > fs.x - 1.0 || q.y > fs.y - 1.0 {
        textureStore(dst, p, vec4<f32>(0.0, 0.0, 0.0, 1.0));
        return;
    }
    let f10_at_q = sample_clamped_c(q.x, q.y).zw;
    let fb_err = length(f01 + f10_at_q);
    let max_fb = max(u.p.x, 1.0);
    if fb_err > max_fb {
        textureStore(dst, p, vec4<f32>(0.0, 0.0, fb_err, 1.0));
        return;
    }
    let luma1_warped = sample_clamped_a(q.x, q.y).y;
    let photo_err = abs(luma0 - luma1_warped);
    textureStore(dst, p, vec4<f32>(photo_err, 1.0, fb_err, 1.0));
}

fn luma_of(c: vec4<f32>) -> f32 {
    let rgb = clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    return 0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b;
}

// Sobel edge extraction + JFA Euclidean seed initialization on `tex_a`.
// Outputs `vec4(seed_x, seed_y, is_edge, mag)`.
@compute @workgroup_size(16, 16)
fn sobel_edges(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let s = vec2<i32>(size);
    let p = vec2<i32>(id.xy);
    let xm = max(p.x - 1, 0);
    let xp = min(p.x + 1, s.x - 1);
    let ym = max(p.y - 1, 0);
    let yp = min(p.y + 1, s.y - 1);
    let tl = luma_of(textureLoad(tex_a, vec2<i32>(xm, ym), 0));
    let tc = luma_of(textureLoad(tex_a, vec2<i32>(p.x, ym), 0));
    let tr = luma_of(textureLoad(tex_a, vec2<i32>(xp, ym), 0));
    let ml = luma_of(textureLoad(tex_a, vec2<i32>(xm, p.y), 0));
    let mr = luma_of(textureLoad(tex_a, vec2<i32>(xp, p.y), 0));
    let bl = luma_of(textureLoad(tex_a, vec2<i32>(xm, yp), 0));
    let bc = luma_of(textureLoad(tex_a, vec2<i32>(p.x, yp), 0));
    let br = luma_of(textureLoad(tex_a, vec2<i32>(xp, yp), 0));
    let gx = (tr + 2.0 * mr + br) - (tl + 2.0 * ml + bl);
    let gy = (bl + 2.0 * bc + br) - (tl + 2.0 * tc + tr);
    let mag = length(vec2<f32>(gx, gy)) * 0.25;
    if mag >= u.p.x {
        textureStore(dst, p, vec4<f32>(f32(p.x), f32(p.y), 1.0, mag));
    } else {
        textureStore(dst, p, vec4<f32>(-1.0, -1.0, 0.0, mag));
    }
}

// 9-neighbor Jump-Flood Euclidean nearest-edge propagation (`step = u.a.x`).
// Reads `tex_a`, writes `dst` with `vec4(best_seed_x, best_seed_y, has_seed, dist_sq)`.
@compute @workgroup_size(16, 16)
fn jfa_edge_step(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let s = vec2<i32>(size);
    let p = vec2<i32>(id.xy);
    let pf = vec2<f32>(f32(p.x), f32(p.y));
    let step = i32(max(u.a.x, 1u));
    var best_seed = vec2<f32>(-1.0, -1.0);
    var best_d2 = 1e30;
    var has_any = 0.0;
    for (var dy = -1; dy <= 1; dy++) {
        let ny = p.y + dy * step;
        if ny < 0 || ny >= s.y {
            continue;
        }
        for (var dx = -1; dx <= 1; dx++) {
            let nx = p.x + dx * step;
            if nx < 0 || nx >= s.x {
                continue;
            }
            let cand = textureLoad(tex_a, vec2<i32>(nx, ny), 0);
            if cand.z > 0.5 {
                let d = cand.xy - pf;
                let d2 = dot(d, d);
                if d2 < best_d2 {
                    best_d2 = d2;
                    best_seed = cand.xy;
                    has_any = 1.0;
                }
            }
        }
    }
    textureStore(dst, p, vec4<f32>(best_seed.x, best_seed.y, has_any, best_d2));
}

// Bidirectional Chamfer distance map:
// `tex_a` = edge seed map of A (`z > 0.5` on edge), `tex_b` = JFA nearest-edge map of B,
// `tex_c` = edge seed map of B? Actually evaluated per direction:
// Outputs `vec4(dist_a_to_b_if_edge_a, is_edge_a, 0.0, 1.0)`.
@compute @workgroup_size(16, 16)
fn chamfer_map(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let edge_a = textureLoad(tex_a, p, 0).z;
    if edge_a <= 0.5 {
        textureStore(dst, p, vec4<f32>(0.0, 0.0, 0.0, 1.0));
        return;
    }
    let jfa_b = textureLoad(tex_b, p, 0);
    if jfa_b.z <= 0.5 {
        textureStore(dst, p, vec4<f32>(0.0, 0.0, 0.0, 1.0));
        return;
    }
    let d = length(jfa_b.xy - vec2<f32>(f32(p.x), f32(p.y)));
    textureStore(dst, p, vec4<f32>(d, 1.0, 0.0, 1.0));
}
