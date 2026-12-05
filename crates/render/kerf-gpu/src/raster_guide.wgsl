// GPU compute 2x2 MSAA 3D guide rasterizer for AI-render passes (Ids, Depth/Relative, Normals,
// Motion) reading the lock-free tile lists built by `raster_bin.wgsl`.
//
// Determinism invariant: depth ties resolve by canonical triangle index (`ti < best_tri`), making
// subsample visibility invariant to concurrent atomic insertion order in `raster_bin`.

struct GuideU {
    size: vec4<u32>,     // canvas w, h, tiles_x, tri_stride
    mode: vec4<u32>,     // pass_mode (0=Ids, 1=Depth, 2=Normals, 3=Motion), write_depth, first_row, first_col
    cam_r: vec4<f32>,    // camera right.xyz, focal
    cam_d: vec4<f32>,    // camera down.xyz, center_x
    cam_f: vec4<f32>,    // camera forward.xyz, center_y
    guide: vec4<f32>,    // near_unit (Depth), next_focal (Motion), next_cx, next_cy
    guide2: vec4<f32>,   // next_near, most_motion, hard_ids (1.0=hard), max_nodes
    tile: vec4<u32>,     // a tile's width in pixels as a shift, then unused
};

@group(0) @binding(0) var<uniform> u: GuideU;
@group(0) @binding(1) var<storage, read> tris: array<f32>;
@group(0) @binding(2) var<storage, read> tile_head: array<u32>;
@group(0) @binding(3) var<storage, read> nodes: array<u32>;
@group(0) @binding(4) var<storage, read> id_colors: array<vec4<f32>>;
@group(0) @binding(5) var dst: texture_storage_2d<rgba32float, write>;
@group(0) @binding(6) var depth_out: texture_storage_2d<r32float, write>;

const EMPTY: u32 = 0xffffffffu;
const NO_DEPTH: f32 = 1e30;

const MODE_IDS: u32 = 0u;
const MODE_DEPTH: u32 = 1u;
const MODE_NORMALS: u32 = 2u;
const MODE_MOTION: u32 = 3u;
const MODE_CLAY: u32 = 4u;

fn srgb_to_lin1(v: f32) -> f32 {
    let c = clamp(v, 0.0, 1.0);
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn unit3(v: vec3<f32>) -> vec3<f32> {
    let l = sqrt(dot(v, v));
    return select(v, v / l, l > 1e-12);
}

// Exact antisymmetric Pineda half-space edge function (eliminates shared-edge f32 cracks).
fn canon_edge(px: f32, py: f32, qx: f32, qy: f32, sx: f32, sy: f32) -> f32 {
    if py < qy || (py == qy && px < qx) {
        return (qx - px) * (sy - py) - (qy - py) * (sx - px);
    }
    return -((px - qx) * (sy - qy) - (py - qy) * (sx - qx));
}

fn write_out(p: vec2<u32>, color: vec4<f32>, depth: f32) {
    textureStore(dst, vec2<i32>(p), color);
    if u.mode.y != 0u {
        let dp = vec2<i32>(i32(p.x + u.mode.w), i32(p.y + u.mode.z));
        textureStore(depth_out, dp, vec4(depth, 0.0, 0.0, 0.0));
    }
}

@compute @workgroup_size(16, 16)
fn raster_guide(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= u.size.x || id.y >= u.size.y {
        return;
    }
    let tx = id.x >> u.tile.x;
    let ty = id.y >> u.tile.x;
    var node = tile_head[ty * u.size.z + tx];
    if node == 0u {
        write_out(id.xy, vec4(0.0), NO_DEPTH);
        return;
    }

    let stride = u.size.w;
    let max_steps = u32(max(u.guide2.w, 1.0));
    let sx_base = f32(id.x * 2u) + 0.5;
    let sy_base = f32(id.y * 2u) + 0.5;
    let sub_x = array<f32, 4>(sx_base, sx_base + 1.0, sx_base, sx_base + 1.0);
    let sub_y = array<f32, 4>(sy_base, sy_base, sy_base + 1.0, sy_base + 1.0);

    var best_tri = array<u32, 4>(EMPTY, EMPTY, EMPTY, EMPTY);
    var best_z = array<f32, 4>(NO_DEPTH, NO_DEPTH, NO_DEPTH, NO_DEPTH);
    var best_b0 = array<f32, 4>(0.0, 0.0, 0.0, 0.0);
    var best_b1 = array<f32, 4>(0.0, 0.0, 0.0, 0.0);

    var steps = 0u;
    while node != 0u && steps < max_steps {
        steps += 1u;
        let slot = node - 1u;
        let ti = nodes[slot * 2u];
        node = nodes[slot * 2u + 1u];
        let base = ti * stride;
        let ax = tris[base];
        let ay = tris[base + 1u];
        let iz0 = tris[base + 2u];
        let bx = tris[base + 3u];
        let by = tris[base + 4u];
        let iz1 = tris[base + 5u];
        let cx = tris[base + 6u];
        let cy = tris[base + 7u];
        let iz2 = tris[base + 8u];
        let area = tris[base + 22u];
        let owns = u32(tris[base + 23u] + 0.5);
        let own0 = (owns & 1u) != 0u;
        let own1 = (owns & 2u) != 0u;
        let own2 = (owns & 4u) != 0u;

        // Fast pixel-2x2 bounding-box reject before subsample edge tests.
        let min_x = min(min(ax, bx), cx);
        let max_x = max(max(ax, bx), cx);
        let min_y = min(min(ay, by), cy);
        let max_y = max(max(ay, by), cy);
        if max_x < sx_base || min_x > sx_base + 1.0 || max_y < sy_base || min_y > sy_base + 1.0 {
            continue;
        }

        for (var s = 0u; s < 4u; s++) {
            let px = sub_x[s];
            let py = sub_y[s];
            let e0 = canon_edge(bx, by, cx, cy, px, py);
            if !(e0 > 0.0 || (e0 == 0.0 && own0)) {
                continue;
            }
            let e1 = canon_edge(cx, cy, ax, ay, px, py);
            if !(e1 > 0.0 || (e1 == 0.0 && own1)) {
                continue;
            }
            let e2 = canon_edge(ax, ay, bx, by, px, py);
            if !(e2 > 0.0 || (e2 == 0.0 && own2)) {
                continue;
            }
            let s0 = e0 * iz0;
            let s1 = e1 * iz1;
            let s2 = e2 * iz2;
            let s_sum = s0 + s1 + s2;
            if s_sum <= 0.0 {
                continue;
            }
            let ahead = area / s_sum;
            let cur_z = best_z[s];
            if ahead < cur_z || (ahead == cur_z && ti < best_tri[s]) {
                best_z[s] = ahead;
                best_tri[s] = ti;
                best_b0[s] = s0 / s_sum;
                best_b1[s] = s1 / s_sum;
            }
        }
    }

    var hits = 0u;
    var min_z = NO_DEPTH;
    for (var s = 0u; s < 4u; s++) {
        if best_tri[s] != EMPTY {
            hits += 1u;
            min_z = min(min_z, best_z[s]);
        }
    }
    if hits == 0u {
        write_out(id.xy, vec4(0.0), NO_DEPTH);
        return;
    }

    let pass_mode = u.mode.x;
    if pass_mode == MODE_IDS {
        if u.guide2.z > 0.5 {
            // Hard-edged ID matte: keep pixel iff at least 2 subsamples are covered; pick the
            // frontmost clip that reaches >= 2 subsamples (matching per-mesh hard-edge by_depth),
            // falling back to the frontmost hit clip when 2+ subsamples span different clips.
            if hits < 2u {
                write_out(id.xy, vec4(0.0), NO_DEPTH);
                return;
            }
            var clips = array<u32, 4>(EMPTY, EMPTY, EMPTY, EMPTY);
            for (var s = 0u; s < 4u; s++) {
                if best_tri[s] != EMPTY {
                    let tag = u32(tris[best_tri[s] * stride + 21u] + 0.5);
                    clips[s] = tag >> 1u;
                }
            }
            var pick_clip = EMPTY;
            var pick_z = NO_DEPTH;
            for (var s = 0u; s < 4u; s++) {
                let c = clips[s];
                if c == EMPTY {
                    continue;
                }
                var cnt = 0u;
                var cz = NO_DEPTH;
                for (var k = 0u; k < 4u; k++) {
                    if clips[k] == c {
                        cnt += 1u;
                        cz = min(cz, best_z[k]);
                    }
                }
                if cnt >= 2u && cz < pick_z {
                    pick_z = cz;
                    pick_clip = c;
                }
            }
            if pick_clip == EMPTY {
                for (var s = 0u; s < 4u; s++) {
                    if best_tri[s] != EMPTY && best_z[s] < pick_z {
                        pick_z = best_z[s];
                        pick_clip = clips[s];
                    }
                }
            }
            let col = id_colors[pick_clip].rgb;
            write_out(id.xy, vec4(col, 1.0), pick_z);
            return;
        }
        var sum = vec4(0.0);
        for (var s = 0u; s < 4u; s++) {
            if best_tri[s] != EMPTY {
                let tag = u32(tris[best_tri[s] * stride + 21u] + 0.5);
                let col = id_colors[tag >> 1u].rgb;
                sum += vec4(col * 0.25, 0.25);
            }
        }
        write_out(id.xy, sum, min_z);
        return;
    }

    var sum = vec4(0.0);

    for (var s = 0u; s < 4u; s++) {
        let ti = best_tri[s];
        if ti == EMPTY {
            continue;
        }
        let base = ti * stride;
        let ahead = best_z[s];
        let b0 = best_b0[s];
        let b1 = best_b1[s];
        let b2 = 1.0 - b0 - b1;
        var col = vec3(0.0);

        if pass_mode == MODE_DEPTH {
            let near_unit = u.guide.x;
            let nearness = near_unit / (near_unit + max(ahead, 0.0));
            let g = srgb_to_lin1(nearness);
            col = vec3(g, g, g);
        } else if pass_mode == MODE_NORMALS || pass_mode == MODE_CLAY {
            let n0 = vec3(tris[base + 9u], tris[base + 10u], tris[base + 11u]);
            let n1 = vec3(tris[base + 12u], tris[base + 13u], tris[base + 14u]);
            let n2 = vec3(tris[base + 15u], tris[base + 16u], tris[base + 17u]);
            var n = unit3(n0 * b0 + n1 * b1 + n2 * b2);
            let ray_s = u.cam_r.xyz * (sub_x[s] * 0.5 - u.cam_d.w)
                + u.cam_d.xyz * (sub_y[s] * 0.5 - u.cam_f.w)
                + u.cam_f.xyz * u.cam_r.w;
            let hit = ray_s * (ahead / max(u.cam_r.w, 1e-12));
            if dot(-hit, n) < 0.0 {
                n = -n;
            }
            let sx = dot(n, u.cam_r.xyz);
            let sy = -dot(n, u.cam_d.xyz);
            let sz = -dot(n, u.cam_f.xyz);
            if pass_mode == MODE_NORMALS {
                col = vec3(
                    srgb_to_lin1(0.5 + 0.5 * clamp(sx, -1.0, 1.0)),
                    srgb_to_lin1(0.5 + 0.5 * clamp(sy, -1.0, 1.0)),
                    srgb_to_lin1(0.5 + 0.5 * clamp(sz, -1.0, 1.0)),
                );
            } else {
                // Studio half-Lambert key + rim fill matching `three_d::Scene::clay`.
                let key = 0.5 + 0.5 * (sx * -0.35 + sy * 0.55 + sz * 0.7582875);
                let fill = max(0.0, sx * 0.60 + sy * 0.20 + sz * 0.7745967);
                let g = srgb_to_lin1(clamp(0.18 + 0.54 * key + 0.16 * fill, 0.0, 1.0));
                col = vec3(g, g, g);
            }
        } else {
            // MODE_MOTION: perspective-correct next-frame camera-space interpolation.
            let l0 = vec3(tris[base + 24u], tris[base + 25u], tris[base + 26u]);
            let l1 = vec3(tris[base + 27u], tris[base + 28u], tris[base + 29u]);
            let l2 = vec3(tris[base + 30u], tris[base + 31u], tris[base + 32u]);
            let later = l0 * b0 + l1 * b1 + l2 * b2;
            var mv = vec2(0.0);
            if later.z > u.guide2.x {
                let inv_lz = u.guide.y / later.z;
                let to_x = u.guide.z + later.x * inv_lz;
                let to_y = u.guide.w + later.y * inv_lz;
                let from_x = sub_x[s] * 0.5;
                let from_y = sub_y[s] * 0.5;
                mv = vec2(to_x - from_x, to_y - from_y);
            }
            let most = max(u.guide2.y, 1e-6);
            col = vec3(
                srgb_to_lin1(0.5 + 0.5 * clamp(mv.x / most, -1.0, 1.0)),
                srgb_to_lin1(0.5 + 0.5 * clamp(mv.y / most, -1.0, 1.0)),
                1.0,
            );
        }
        sum += vec4(col * 0.25, 0.25);
    }
    write_out(id.xy, sum, min_z);
}
