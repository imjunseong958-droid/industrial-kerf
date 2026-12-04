
// Clips in depth that cross, over `src` (`three_d::composite_by_depth`). Appended to `picture.wgsl`
// for its blend modes: `aux` holds the clips' pictures one below another, and `depths` how far along
// the camera's way each is at each pixel.

struct Layer {
    opacity: f32,
    blend: u32,
    unused: vec2<u32>,
};

@group(0) @binding(4) var depths: texture_2d<f32>;
@group(0) @binding(5) var<storage, read> layers: array<Layer>;
@group(0) @binding(6) var depth_out: texture_storage_2d<r32float, write>;

const SAME_DEPTH: f32 = 0.01;
const MOST_LAYERS: u32 = 32u;
const NOT_THERE: f32 = 1e29;

fn tile_origin(layer: u32, size: vec2<i32>, cols: u32) -> vec2<i32> {
    let col = i32(layer % cols);
    let row = i32(layer / cols);
    return vec2(col * size.x, row * size.y);
}

fn depth_of(layer: u32, x: i32, y: i32, size: vec2<i32>, cols: u32) -> f32 {
    let o = tile_origin(layer, size, cols);
    return textureLoad(depths, vec2(x + o.x, y + o.y), 0).r;
}

// `cover`: how much of a pixel the nearer of two planes covers in front of the farther.
fn cover(far: u32, near: u32, x: i32, y: i32, size: vec2<i32>, cols: u32) -> f32 {
    let df_here = depth_of(far, x, y, size, cols);
    let dn_here = depth_of(near, x, y, size, cols);
    let here = df_here - dn_here;
    let w = size.x;
    let h = size.y;
    var change_across = 0.0;
    if x + 1 < w {
        let df_a = depth_of(far, x + 1, y, size, cols);
        let dn_a = depth_of(near, x + 1, y, size, cols);
        if df_a < NOT_THERE && dn_a < NOT_THERE {
            change_across = abs((df_a - dn_a) - here);
        }
    } else if x > 0 {
        let df_a = depth_of(far, x - 1, y, size, cols);
        let dn_a = depth_of(near, x - 1, y, size, cols);
        if df_a < NOT_THERE && dn_a < NOT_THERE {
            change_across = abs((df_a - dn_a) - here);
        }
    }
    var change_down = 0.0;
    if y + 1 < h {
        let df_d = depth_of(far, x, y + 1, size, cols);
        let dn_d = depth_of(near, x, y + 1, size, cols);
        if df_d < NOT_THERE && dn_d < NOT_THERE {
            change_down = abs((df_d - dn_d) - here);
        }
    } else if y > 0 {
        let df_d = depth_of(far, x, y - 1, size, cols);
        let dn_d = depth_of(near, x, y - 1, size, cols);
        if df_d < NOT_THERE && dn_d < NOT_THERE {
            change_down = abs((df_d - dn_d) - here);
        }
    }
    let change = change_across + change_down;
    if change < 1e-3 {
        return 1.0;
    }
    return min(0.5 + max(here, 0.0) / change, 1.0);
}

@compute @workgroup_size(16, 16)
fn by_depth(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let size = vec2<i32>(textureDimensions(dst));
    let x = i32(id.x);
    let y = i32(id.y);
    let cols = max(u.a.z, 1u);
    let count = min(arrayLength(&layers), MOST_LAYERS);
    var here: array<u32, 32>;
    var held = 0u;
    for (var index = 0u; index < count; index++) {
        let o = tile_origin(index, size, cols);
        if textureLoad(aux, vec2(x + o.x, y + o.y), 0).a <= 0.0 {
            continue;
        }
        // Past all that is farther, and at the same depth past those too, so that clips that do not
        // differ stack as their tracks do.
        let depth = depth_of(index, x, y, size, cols);
        var place = held;
        for (var other = 0u; other < held; other++) {
            if depth_of(here[other], x, y, size, cols) < depth - SAME_DEPTH {
                place = other;
                break;
            }
        }
        for (var moved = held; moved > place; moved--) {
            here[moved] = here[moved - 1u];
        }
        here[place] = index;
        held += 1u;
    }
    var out = textureLoad(src, vec2(x, y), 0);
    var top_d = 1e30;
    for (var place = 0u; place < held; place++) {
        let index = here[place];
        var shared_by = 1.0;
        if place > 0u {
            shared_by = cover(here[place - 1u], index, x, y, size, cols);
        }
        if u.a.x != 0u {
            if shared_by < 0.5 {
                continue;
            }
            shared_by = 1.0;
        }
        let o = tile_origin(index, size, cols);
        let color = textureLoad(aux, vec2(x + o.x, y + o.y), 0);
        out = mix(out, color * (layers[index].opacity * shared_by), id.xy, layers[index].blend);
        top_d = depth_of(index, x, y, size, cols);
    }
    textureStore(dst, vec2(x, y), out);
    if u.a.y != 0u {
        textureStore(depth_out, vec2(x, y), vec4(top_d, 0.0, 0.0, 0.0));
    }
}
