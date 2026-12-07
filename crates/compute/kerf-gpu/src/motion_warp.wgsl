// GPU-native 16x16 tile-binned mesh warp (`image.warp`) matching `kerf_image::warp::warp`:
// unmoved tiles copy `src` in one load; moved tiles evaluate exact barycentric coordinates over
// only the triangles intersecting that tile and sample `src` with clamped bilinear interpolation.

struct WarpUniforms {
    width: u32,
    height: u32,
    tiles_x: u32,
    tiles_y: u32,
};

struct WarpTri {
    ab: vec4<f32>,    // ax, ay, bx, by
    c_inv: vec4<f32>, // cx, cy, inv_area, 0.0
    sab: vec4<f32>,   // sa.x, sa.y, sb.x, sb.y
    sc: vec4<f32>,    // sc.x, sc.y, 0.0, 0.0
};

@group(0) @binding(0) var<uniform> u: WarpUniforms;
@group(0) @binding(1) var src: texture_2d<f32>;
@group(0) @binding(2) var dst: texture_storage_2d<rgba32float, write>;
@group(0) @binding(3) var<storage, read> tris: array<WarpTri>;
@group(0) @binding(4) var<storage, read> tile_offsets: array<u32>;
@group(0) @binding(5) var<storage, read> tile_refs: array<u32>;

fn sample_bilinear_clamped(x: f32, y: f32) -> vec4<f32> {
    let max_x = f32(u.width - 1u);
    let max_y = f32(u.height - 1u);
    let fx = clamp(x - 0.5, 0.0, max_x);
    let fy = clamp(y - 0.5, 0.0, max_y);
    let x0 = i32(floor(fx));
    let y0 = i32(floor(fy));
    let x1 = min(x0 + 1, i32(u.width) - 1);
    let y1 = min(y0 + 1, i32(u.height) - 1);
    let tx = fx - f32(x0);
    let ty = fy - f32(y0);
    let a = textureLoad(src, vec2<i32>(x0, y0), 0);
    let b = textureLoad(src, vec2<i32>(x1, y0), 0);
    let c = textureLoad(src, vec2<i32>(x0, y1), 0);
    let d = textureLoad(src, vec2<i32>(x1, y1), 0);
    return mix(mix(a, b, tx), mix(c, d, tx), ty);
}

@compute @workgroup_size(16, 16)
fn warp_mesh(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= u.width || id.y >= u.height {
        return;
    }
    let tx = id.x >> 4u;
    let ty = id.y >> 4u;
    let tile_idx = ty * u.tiles_x + tx;
    let start = tile_offsets[tile_idx];
    let end = tile_offsets[tile_idx + 1u];

    if start < end {
        let px = f32(id.x) + 0.5;
        let py = f32(id.y) + 0.5;
        var ti = end;
        while ti > start {
            ti--;
            let tri = tris[tile_refs[ti]];
            let a = tri.ab.xy;
            let b = tri.ab.zw;
            let c = tri.c_inv.xy;
            let inv = tri.c_inv.z;
            let w0 = ((b.x - px) * (c.y - py) - (b.y - py) * (c.x - px)) * inv;
            let w1 = ((c.x - px) * (a.y - py) - (c.y - py) * (a.x - px)) * inv;
            let w2 = 1.0 - w0 - w1;
            if w0 >= -1e-5 && w1 >= -1e-5 && w2 >= -1e-5 {
                let sx = w0 * tri.sab.x + w1 * tri.sab.z + w2 * tri.sc.x;
                let sy = w0 * tri.sab.y + w1 * tri.sab.w + w2 * tri.sc.y;
                textureStore(dst, vec2<i32>(id.xy), sample_bilinear_clamped(sx, sy));
                return;
            }
        }
    }

    textureStore(dst, vec2<i32>(id.xy), textureLoad(src, vec2<i32>(id.xy), 0));
}
