// The GPU's side of effects in `vfx` and `effects` (Wonder Glow, Glint, RGB Split, Noise, Wave Warp,
// the keys, Radial Zoom Blur, Mosaic, Lens Distortion, the Cineon Converter, and the
// color effects kept from EffectCraft), and of holding values over 1 for them, with the arithmetic of the CPU code they mirror, which is the reference.

struct U {
    a: vec4<u32>,
    b: vec4<u32>,
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
    p3: vec4<f32>,
    p4: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var src: texture_2d<f32>;
@group(0) @binding(2) var dst: texture_storage_2d<rgba32float, write>;
@group(0) @binding(3) var aux: texture_2d<f32>;

fn inside(id: vec3<u32>) -> bool {
    let size = textureDimensions(dst);
    return id.x < size.x && id.y < size.y;
}

fn srgb_to_linear(v: vec3<f32>) -> vec3<f32> {
    let hi = pow((max(v, vec3(0.0)) + 0.055) / 1.055, vec3(2.4));
    return select(hi, v / 12.92, v <= vec3(0.04045));
}

fn linear_to_srgb(v: vec3<f32>) -> vec3<f32> {
    let hi = 1.055 * pow(max(v, vec3(0.0)), vec3(1.0 / 2.4)) - 0.055;
    return select(hi, v * 12.92, v <= vec3(0.0031308));
}

fn luma(c: vec3<f32>) -> f32 {
    return 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
}

fn load_or_clear(p: vec2<i32>) -> vec4<f32> {
    let size = vec2<i32>(textureDimensions(src));
    if p.x < 0 || p.y < 0 || p.x >= size.x || p.y >= size.y {
        return vec4(0.0);
    }
    return textureLoad(src, p, 0);
}

// Bilinear, transparent outside the picture (`Image::sample_bilinear`).
fn sample(x: f32, y: f32) -> vec4<f32> {
    let f = vec2(x, y) - 0.5;
    let p0 = floor(f);
    let t = f - p0;
    let p = vec2<i32>(p0);
    let a = load_or_clear(p);
    let b = load_or_clear(p + vec2(1, 0));
    let c = load_or_clear(p + vec2(0, 1));
    let d = load_or_clear(p + vec2(1, 1));
    let top = a + (b - a) * t.x;
    let bottom = c + (d - c) * t.x;
    return top + (bottom - top) * t.y;
}

// Bilinear, the nearest edge pixel outside the picture (`Image::sample_bilinear_clamped`).
fn bilinear_clamped(picture: texture_2d<f32>, x: f32, y: f32) -> vec4<f32> {
    let size = vec2<i32>(textureDimensions(picture));
    let f = clamp(vec2(x, y) - 0.5, vec2(0.0), vec2<f32>(size - 1));
    let p0 = vec2<i32>(f);
    let p1 = min(p0 + 1, size - 1);
    let t = f - vec2<f32>(p0);
    let a = textureLoad(picture, p0, 0);
    let b = textureLoad(picture, vec2(p1.x, p0.y), 0);
    let c = textureLoad(picture, vec2(p0.x, p1.y), 0);
    let d = textureLoad(picture, p1, 0);
    let top = a + (b - a) * t.x;
    let bottom = c + (d - c) * t.x;
    return top + (bottom - top) * t.y;
}

// 32-bit multiply with the high word.
fn mul32(a: u32, b: u32) -> vec2<u32> {
    let a0 = a & 0xffffu;
    let a1 = a >> 16u;
    let b0 = b & 0xffffu;
    let b1 = b >> 16u;
    let p00 = a0 * b0;
    let p01 = a0 * b1;
    let p10 = a1 * b0;
    let p11 = a1 * b1;
    let mid = (p00 >> 16u) + (p01 & 0xffffu) + (p10 & 0xffffu);
    return vec2((mid << 16u) | (p00 & 0xffffu), p11 + (p01 >> 16u) + (p10 >> 16u) + (mid >> 16u));
}

fn mul64(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let p = mul32(a.x, b.x);
    return vec2(p.x, p.y + a.x * b.y + a.y * b.x);
}

fn shr64(a: vec2<u32>, n: u32) -> vec2<u32> {
    return vec2((a.x >> n) | (a.y << (32u - n)), a.y >> n);
}

// `effects::hash3`, with `z` already multiplied by its constant.
fn hash3(x: u32, y: u32, z: vec2<u32>) -> f32 {
    var h = mul64(vec2(x, 0u), vec2(0x7F4A7C15u, 0x9E3779B9u))
        ^ mul64(vec2(y, 0u), vec2(0x27D4EB4Fu, 0xC2B2AE3Du))
        ^ z;
    h = h ^ shr64(h, 31u);
    h = mul64(h, vec2(0x1CE4E5B9u, 0xBF58476Du));
    h = h ^ shr64(h, 29u);
    return f32(h.y >> 8u) / 16777216.0;
}

// `color::noise`. a.x: colored; a.y: clip; a.zw, b.xy, b.zw: the frame's three hashes; p0: amount,
// grain.
@compute @workgroup_size(16, 16)
fn noise(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    if c.a <= 0.0 {
        textureStore(dst, p, c);
        return;
    }
    let gx = u32(f32(id.x) / u.p0.y);
    let gy = u32(f32(id.y) / u.p0.y);
    let n0 = hash3(gx, gy, u.a.zw) - 0.5;
    var n = vec3(n0);
    if u.a.x != 0u {
        n = vec3(n0, hash3(gx, gy, u.b.xy) - 0.5, hash3(gx, gy, u.b.zw) - 0.5);
    }
    var o = linear_to_srgb(max(c.rgb / c.a, vec3(0.0))) + n * u.p0.x;
    if u.a.y != 0u {
        o = clamp(o, vec3(0.0), vec3(1.0));
    }
    textureStore(dst, p, vec4(srgb_to_linear(clamp(o, vec3(0.0), vec3(1.0))) * c.a, c.a));
}

fn dec3(v: vec3<f32>) -> vec3<f32> {
    return srgb_to_linear(clamp(v, vec3(0.0), vec3(1.0)));
}

fn enc3(v: vec3<f32>) -> vec3<f32> {
    return linear_to_srgb(max(v, vec3(0.0)));
}

// `Image::unpremul`.
fn straight(c: vec4<f32>) -> vec3<f32> {
    if c.a <= 1e-6 {
        return vec3(0.0);
    }
    return c.rgb / c.a;
}

fn ycbcr709(v: vec3<f32>) -> vec3<f32> {
    let kr = 0.2126;
    let kb = 0.0722;
    let y = kr * v.r + (1.0 - kr - kb) * v.g + kb * v.b;
    return vec3(y, (v.b - y) / (2.0 * (1.0 - kb)), (v.r - y) / (2.0 * (1.0 - kr)));
}

fn rgb_to_hsl(c: vec3<f32>) -> vec3<f32> {
    let mx = max(max(c.r, c.g), c.b);
    let mn = min(min(c.r, c.g), c.b);
    let l = (mx + mn) / 2.0;
    if abs(mx - mn) < 1e-7 {
        return vec3(0.0, 0.0, l);
    }
    let d = mx - mn;
    let s = select(d / (mx + mn), d / (2.0 - mx - mn), l > 0.5);
    var h: f32;
    if mx == c.r {
        h = (c.g - c.b) / d + select(0.0, 6.0, c.g < c.b);
    } else if mx == c.g {
        h = (c.b - c.r) / d + 2.0;
    } else {
        h = (c.r - c.g) / d + 4.0;
    }
    return vec3(h / 6.0, s, l);
}

fn hsl_channel(p: f32, q: f32, t0: f32) -> f32 {
    var t = t0;
    if t < 0.0 { t += 1.0; }
    if t > 1.0 { t -= 1.0; }
    if t < 1.0 / 6.0 { return p + (q - p) * 6.0 * t; }
    if t < 0.5 { return q; }
    if t < 2.0 / 3.0 { return p + (q - p) * (2.0 / 3.0 - t) * 6.0; }
    return p;
}

fn hsl_to_rgb(h: vec3<f32>) -> vec3<f32> {
    if h.y <= 0.0 {
        return vec3(h.z);
    }
    let q = select(h.z + h.y - h.z * h.y, h.z * (1.0 + h.y), h.z < 0.5);
    let p = 2.0 * h.z - q;
    return vec3(
        hsl_channel(p, q, h.x + 1.0 / 3.0),
        hsl_channel(p, q, h.x),
        hsl_channel(p, q, h.x - 1.0 / 3.0),
    );
}

// `effects::key` for Color Key. p0: the key's y, cb, cr, then tolerance; p1: softness.
@compute @workgroup_size(16, 16)
fn color_key(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    if c.a <= 0.0 {
        textureStore(dst, p, c);
        return;
    }
    let v = enc3(c.rgb / c.a);
    let y = ycbcr709(v);
    let d = length(y.yz - u.p0.yz) + abs(y.x - u.p0.x) * 0.15;
    let a = c.a * clamp((d - u.p0.w) / u.p1.x, 0.0, 1.0);
    textureStore(dst, p, vec4(dec3(v) * a, a));
}

// `effects::apply` for Luma Key. p0: threshold, cutoff.
@compute @workgroup_size(16, 16)
fn luma_key(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    if c.a <= 0.0 {
        textureStore(dst, p, c);
        return;
    }
    let th = u.p0.x;
    let cut = u.p0.y;
    let l = linear_to_srgb(vec3(max(luma(c.rgb / c.a), 0.0))).x;
    var a: f32;
    if l <= cut {
        a = 0.0;
    } else if l >= max(th, cut + 1e-3) {
        a = 1.0;
    } else {
        a = (l - cut) / max(th - cut, 1e-3);
    }
    textureStore(dst, p, c * a);
}

// `color::logo_cutout`. p0: background; p1: threshold, softness. a.x unmultiply, a.y invert.
@compute @workgroup_size(16, 16)
fn logo_cutout(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    if c.a <= 1e-6 {
        textureStore(dst, p, c);
        return;
    }
    let v = enc3(c.rgb / c.a);
    let bg = u.p0.rgb;
    var a0 = 0.0;
    for (var k = 0; k < 3; k++) {
        let d = v[k] - bg[k];
        let room = select(bg[k], 1.0 - bg[k], d >= 0.0);
        if room > 1e-6 {
            a0 = max(a0, abs(d) / room);
        }
    }
    a0 = clamp(a0, 0.0, 1.0);
    let th = u.p1.x;
    var a = clamp((a0 - th) / (max(1.0 - th, 1e-3) * u.p1.y), 0.0, 1.0);
    if u.a.y != 0u {
        a = 1.0 - a;
    }
    var col = v;
    if u.a.x != 0u && a0 > 1e-4 && u.a.y == 0u {
        col = clamp(bg + (v - bg) / a0, vec3(0.0), vec3(1.0));
    }
    let na = a * c.a;
    textureStore(dst, p, vec4(dec3(col) * na, na));
}

// `color::ultra_key`. p0: the key's y, cb, cr, |key|²; p1: gain, highlight, shadow, tolerance;
// p2: pedestal, contrast, mid point, spill; p3: desaturate, range, spill luma; p4: color correction's
// saturation, hue, luminance. a.x output, a.y the dominant channel, a.z whether to correct color.
fn ultra_matte_of(c: vec4<f32>, v: vec3<f32>) -> f32 {
    if c.a <= 1e-6 {
        return 0.0;
    }
    let k = u.p0.xyz;
    let kmag2 = u.p0.w;
    let y = ycbcr709(v);
    let proj = (y.y * k.y + y.z * k.z) / kmag2;
    let perp = length(y.yz - proj * k.yz) / sqrt(kmag2);
    let keyness = clamp(proj, 0.0, 1.5) * (1.0 - smoothstep(0.0, u.p1.w, perp));
    var m = clamp(1.0 - keyness * u.p1.x, 0.0, 1.0);
    m += max(y.x - k.x, 0.0) * u.p1.y * 2.0 * min(keyness, 1.0);
    m += max(k.x - y.x, 0.0) * u.p1.z * 2.0 * min(keyness, 1.0);
    let pedestal = u.p2.x;
    return clamp((clamp(m, 0.0, 1.0) - pedestal) / (1.0 - pedestal), 0.0, 1.0);
}

fn ultra_finish(p: vec2<i32>, c: vec4<f32>, encoded: vec3<f32>, matte: f32) {
    var v = encoded;
    var alpha = matte;
    let contrast = u.p2.y;
    if contrast > 0.0 {
        let g = 1.0 + contrast * 4.0;
        alpha = clamp((alpha - u.p2.z) * g + u.p2.z, 0.0, 1.0);
    }
    let dom = i32(u.a.y);
    let spill = u.p2.w;
    let desat = u.p3.x;
    let range = u.p3.y;
    let sluma = u.p3.z;
    let o1 = v[(dom + 1) % 3];
    let o2 = v[(dom + 2) % 3];
    let limit = max(o1, o2) * (1.0 - range) + (o1 + o2) * 0.5 * range;
    let excess = max(v[dom] - limit, 0.0);
    if excess > 0.0 && spill > 0.0 {
        let l0 = luma(v);
        v[dom] -= excess * spill;
        let l1 = luma(v);
        v = l1 + (v - l1) * (1.0 - desat * min(excess * 4.0, 1.0));
        v += (l0 - l1) * sluma;
    }
    if u.a.z != 0u {
        var h = rgb_to_hsl(clamp(v, vec3(0.0), vec3(1.0)));
        h.x = fract(h.x + u.p4.y);
        h.y = clamp(h.y * u.p4.x, 0.0, 1.0);
        h.z = clamp(h.z * u.p4.z, 0.0, 1.0);
        v = hsl_to_rgb(h);
    }
    let l = dec3(v);
    switch u.a.x {
        case 1u: {
            let g = srgb_to_linear(vec3(alpha)).x;
            textureStore(dst, p, vec4(vec3(g * c.a), c.a));
        }
        case 2u: {
            textureStore(dst, p, vec4(l * c.a, c.a));
        }
        default: {
            let na = alpha * c.a;
            textureStore(dst, p, vec4(l * na, na));
        }
    }
}

// All of it in a pass, when the matte is not cleaned up.
@compute @workgroup_size(16, 16)
fn ultra_key(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    let v = enc3(straight(c));
    ultra_finish(p, c, v, ultra_matte_of(c, v));
}

// Its matte alone, in red, for its Choke and Soften to blur.
@compute @workgroup_size(16, 16)
fn ultra_matte(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    textureStore(dst, p, vec4(ultra_matte_of(c, enc3(straight(c))), 0.0, 0.0, 0.0));
}

// Choke: the matte and its blur (aux), by how far it chokes (p0.x).
@compute @workgroup_size(16, 16)
fn ultra_choke(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let at = u.p0.x;
    let blurred = textureLoad(aux, p, 0).x;
    let choked = clamp((blurred - at) / (1.0 - at), 0.0, 1.0);
    textureStore(dst, p, vec4(min(textureLoad(src, p, 0).x, choked), 0.0, 0.0, 0.0));
}

// The rest of it, with its matte cleaned up in aux.
@compute @workgroup_size(16, 16)
fn ultra_keyed(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    ultra_finish(p, c, enc3(straight(c)), textureLoad(aux, p, 0).x);
}

// `kept::encoded`: premultiplied and sRGB-encoded, as EffectCraft's effects read pictures.
fn kept_in(c: vec4<f32>) -> vec4<f32> {
    if c.a <= 1e-6 {
        return vec4(0.0);
    }
    let v = linear_to_srgb(clamp(c.rgb / c.a, vec3(0.0), vec3(1.0)));
    return vec4(v * c.a, c.a);
}

// `kept::decode_into`, the way back.
fn kept_out(c: vec4<f32>) -> vec4<f32> {
    let a = clamp(c.a, 0.0, 1.0);
    if a <= 1e-6 {
        return vec4(0.0);
    }
    let v = srgb_to_linear(clamp(c.rgb / a, vec3(0.0), vec3(1.0)));
    return vec4(v * a, a);
}

@compute @workgroup_size(16, 16)
fn encode_kept(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    textureStore(dst, p, kept_in(textureLoad(src, p, 0)));
}

@compute @workgroup_size(16, 16)
fn decode_kept(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    textureStore(dst, p, kept_out(textureLoad(src, p, 0)));
}

// `blur3::cc_radial_blur`. a.x its type; p0: center, zoom, arc; p1: quality.
@compute @workgroup_size(16, 16)
fn radial_zoom(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let center = u.p0.xy;
    let zoom = u.p0.z;
    let arc = u.p0.w;
    let kind = u.a.x;
    let d = vec2<f32>(id.xy) + 0.5 - center;
    let r = length(d);
    let span = r * select(abs(zoom), abs(arc), kind >= 3u);
    let n = i32(clamp(ceil(span * u.p1.x / 50.0), 1.0, 256.0));
    if n <= 1 {
        textureStore(dst, p, textureLoad(src, p, 0));
        return;
    }
    var sum = vec4(0.0);
    var weights = 0.0;
    for (var i = 0; i < n; i++) {
        let t = f32(i) / f32(n - 1);
        var at: vec2<f32>;
        var w = 1.0;
        switch kind {
            case 0u: {
                at = center + d * (1.0 - zoom * t);
            }
            case 1u: {
                at = center + d * (1.0 - zoom * t);
                w = (1.0 - t) + 0.05;
            }
            case 2u: {
                at = center + d * (1.0 + zoom * (t - 0.5));
            }
            default: {
                let a = arc * (t - 0.5);
                let s = sin(a);
                let co = cos(a);
                at = center + vec2(d.x * co - d.y * s, d.x * s + d.y * co);
                if kind == 4u {
                    w = (1.0 - abs(2.0 * t - 1.0)) + 0.05;
                }
            }
        }
        sum += sample(at.x, at.y) * w;
        weights += w;
    }
    textureStore(dst, p, sum / weights);
}

// How much of a color is left when it is pulled inside BT.709 toward the gray of its own brightness:
// 1 for one it can hold, and 0 for one with no light in it to keep (`Image::to_gamut`).
fn color_left(c: vec3<f32>) -> f32 {
    let lowest = min(min(c.r, c.g), c.b);
    if lowest >= 0.0 { return 1.0; }
    let gray = 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
    if gray <= 0.0 { return 0.0; }
    return gray / (gray - lowest);
}

fn pulled_inside(c: vec3<f32>, left: f32) -> vec3<f32> {
    if left >= 1.0 { return c; }
    if left <= 0.0 { return vec3(0.0); }
    let gray = 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
    return vec3(gray) + (c - vec3(gray)) * left;
}

fn put_outside(c: vec3<f32>, left: f32) -> vec3<f32> {
    if left >= 1.0 || left <= 0.0 { return c; }
    let gray = 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
    return vec3(gray) + (c - vec3(gray)) / left;
}

// `Image::to_unit`: each pixel brought inside BT.709 and under 1.
@compute @workgroup_size(16, 16)
fn to_unit(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    let held = pulled_inside(c.rgb, color_left(c.rgb));
    let gain = max(max(max(held.r, held.g), held.b), 1.0);
    textureStore(dst, p, vec4(held / gain, c.a));
}

// `Image::from_unit`: `src` put back by what `aux`, as it was before `to_unit`, says.
@compute @workgroup_size(16, 16)
fn from_unit(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    let before = textureLoad(aux, p, 0);
    let left = color_left(before.rgb);
    let held = pulled_inside(before.rgb, left);
    let gain = max(max(max(held.r, held.g), held.b), 1.0);
    textureStore(dst, p, vec4(put_outside(c.rgb * gain, left), c.a));
}

// `Image::to_gamut`: each pixel brought inside BT.709.
@compute @workgroup_size(16, 16)
fn to_gamut(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    textureStore(dst, p, vec4(pulled_inside(c.rgb, color_left(c.rgb)), c.a));
}

// `Image::from_gamut`: `src` put back by what `aux`, as it was before `to_gamut`, says.
@compute @workgroup_size(16, 16)
fn from_gamut(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    let before = textureLoad(aux, p, 0);
    textureStore(dst, p, vec4(put_outside(c.rgb, color_left(before.rgb)), c.a));
}

// ---------------------------------------------------------------------------------------------
// Lumetri past its plain numbers: `lumetri`, `lumetri_advanced`, and `hsl_secondary` in `effects.rs`.
// aux is a table: three rows of curves, when there are any (luma, red, green, blue; hue vs sat, hue vs
// hue, hue vs luma, luma vs sat; sat vs sat), then a LUT's cube below them, a row to each blue.

const CURVE_POINTS: i32 = 1024;

// `Lut3d::apply`, a cube of `size` from row `first` of aux, over its domain.
fn lut_at(r: i32, g: i32, b: i32, size: i32, first: i32) -> vec3<f32> {
    return textureLoad(aux, vec2(r + g * size, first + b), 0).xyz;
}

fn lut_apply(rgb: vec3<f32>, lo: vec3<f32>, hi: vec3<f32>, size: i32, first: i32) -> vec3<f32> {
    let n = vec3<f32>(f32(size - 1));
    let at = clamp((rgb - lo) / (hi - lo), vec3(0.0), vec3(1.0)) * n;
    let r0 = min(i32(at.x), size - 2);
    let g0 = min(i32(at.y), size - 2);
    let b0 = min(i32(at.z), size - 2);
    let fr = at.x - f32(r0);
    let fg = at.y - f32(g0);
    let fb = at.z - f32(b0);
    let c000 = lut_at(r0, g0, b0, size, first);
    let c111 = lut_at(r0 + 1, g0 + 1, b0 + 1, size, first);
    var ca: vec3<f32>;
    var cb: vec3<f32>;
    var w: vec4<f32>;
    if fr > fg {
        if fg > fb {
            ca = lut_at(r0 + 1, g0, b0, size, first);
            cb = lut_at(r0 + 1, g0 + 1, b0, size, first);
            w = vec4(1.0 - fr, fr - fg, fg - fb, fb);
        } else if fr > fb {
            ca = lut_at(r0 + 1, g0, b0, size, first);
            cb = lut_at(r0 + 1, g0, b0 + 1, size, first);
            w = vec4(1.0 - fr, fr - fb, fb - fg, fg);
        } else {
            ca = lut_at(r0, g0, b0 + 1, size, first);
            cb = lut_at(r0 + 1, g0, b0 + 1, size, first);
            w = vec4(1.0 - fb, fb - fr, fr - fg, fg);
        }
    } else if fb > fg {
        ca = lut_at(r0, g0, b0 + 1, size, first);
        cb = lut_at(r0, g0 + 1, b0 + 1, size, first);
        w = vec4(1.0 - fb, fb - fg, fg - fr, fr);
    } else if fb > fr {
        ca = lut_at(r0, g0 + 1, b0, size, first);
        cb = lut_at(r0, g0 + 1, b0 + 1, size, first);
        w = vec4(1.0 - fg, fg - fb, fb - fr, fr);
    } else {
        ca = lut_at(r0, g0 + 1, b0, size, first);
        cb = lut_at(r0 + 1, g0 + 1, b0, size, first);
        w = vec4(1.0 - fg, fg - fr, fr - fb, fb);
    }
    return w.x * c000 + w.y * ca + w.z * cb + w.w * c111;
}

// Each pixel as `gs.encode`, `f`, and `gs.decode` have it, skipping what has no alpha.
// a.x the cube's size, a.y where it starts. p0: its domain's low, p1: its high.
@compute @workgroup_size(16, 16)
fn lumetri_input(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    if c.a <= 1e-6 {
        textureStore(dst, p, c);
        return;
    }
    let v = clamp(enc3(c.rgb / c.a), vec3(0.0), vec3(1.0));
    let out = lut_apply(v, u.p0.xyz, u.p1.xyz, i32(u.a.x), i32(u.a.y));
    textureStore(dst, p, vec4(dec3(out) * c.a, c.a));
}

const MORE_LUT: u32 = 1u;
const MORE_WHEELS: u32 = 2u;
const MORE_LUMA: u32 = 4u;
const MORE_RED: u32 = 8u;
const MORE_GREEN: u32 = 16u;
const MORE_BLUE: u32 = 32u;
const MORE_HUE_SAT: u32 = 64u;
const MORE_HUE_HUE: u32 = 128u;
const MORE_HUE_LUMA: u32 = 256u;
const MORE_LUMA_SAT: u32 = 512u;
const MORE_SAT_SAT: u32 = 1024u;
const MORE_HUES: u32 = 1984u;

fn curve_at(row: i32, channel: i32, x: f32) -> f32 {
    let at = clamp(x, 0.0, 1.0) * f32(CURVE_POINTS - 1);
    let i = i32(at);
    let j = min(i + 1, CURVE_POINTS - 1);
    let a = textureLoad(aux, vec2(i, row), 0)[channel];
    let b = textureLoad(aux, vec2(j, row), 0)[channel];
    return a + (b - a) * (at - f32(i));
}

// a.x which parts run, a.y the cube's size, a.z where it starts. p0: its domain's low, and how much
// of it; p1: its high; p2, p3, p4: the wheels' lift, mid, and gain.
@compute @workgroup_size(16, 16)
fn lumetri_more(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    if c.a <= 1e-6 {
        textureStore(dst, p, c);
        return;
    }
    let parts = u.a.x;
    var v = enc3(c.rgb / c.a);
    if (parts & MORE_LUT) != 0u {
        let unit = clamp(v, vec3(0.0), vec3(1.0));
        let looked = lut_apply(unit, u.p0.xyz, u.p1.xyz, i32(u.a.y), i32(u.a.z));
        v = v + (looked - v) * u.p0.w;
    }
    if (parts & MORE_WHEELS) != 0u {
        let l = clamp(luma(v), 0.0, 1.0);
        let wsh = (1.0 - l) * (1.0 - l);
        let whi = l * l;
        let wmid = max(1.0 - wsh - whi, 0.0);
        v = v + u.p2.xyz * wsh;
        v = v + u.p3.xyz * wmid;
        v = v * (vec3(1.0) + u.p4.xyz * whi);
    }
    if (parts & MORE_LUMA) != 0u {
        v = vec3(curve_at(0, 0, v.x), curve_at(0, 0, v.y), curve_at(0, 0, v.z));
    }
    if (parts & MORE_RED) != 0u {
        v.x = curve_at(0, 1, v.x);
    }
    if (parts & MORE_GREEN) != 0u {
        v.y = curve_at(0, 2, v.y);
    }
    if (parts & MORE_BLUE) != 0u {
        v.z = curve_at(0, 3, v.z);
    }
    if (parts & MORE_HUES) != 0u {
        var h = rgb_to_hsl(clamp(v, vec3(0.0), vec3(1.0)));
        let h0 = h.x;
        let s0 = h.y;
        let l0 = h.z;
        if (parts & MORE_HUE_HUE) != 0u {
            h.x = fract(h.x + (curve_at(1, 1, h0) - 0.5));
        }
        var sm = 1.0;
        if (parts & MORE_HUE_SAT) != 0u {
            sm *= curve_at(1, 0, h0) * 2.0;
        }
        if (parts & MORE_LUMA_SAT) != 0u {
            sm *= curve_at(1, 3, l0) * 2.0;
        }
        if (parts & MORE_SAT_SAT) != 0u {
            sm *= curve_at(2, 0, s0) * 2.0;
        }
        h.y = clamp(h.y * sm, 0.0, 1.0);
        if (parts & MORE_HUE_LUMA) != 0u {
            h.z = clamp(h.z + (curve_at(1, 2, h0) - 0.5) * 0.5, 0.0, 1.0);
        }
        v = hsl_to_rgb(h);
    }
    textureStore(dst, p, vec4(dec3(v) * c.a, c.a));
}

// The HSL Secondary's key, in red. p0: hue center, hue range, saturation min, luma min; p1: luma max,
// soften.
@compute @workgroup_size(16, 16)
fn hsl_key(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    var key = 0.0;
    if c.a > 1e-6 {
        let h = rgb_to_hsl(clamp(enc3(c.rgb / c.a), vec3(0.0), vec3(1.0)));
        let soft = u.p1.y;
        let dh = min(abs(h.x - u.p0.x), 1.0 - abs(h.x - u.p0.x));
        let mh = 1.0 - clamp((dh - u.p0.y / 2.0) / soft, 0.0, 1.0);
        let ms = clamp((h.y - u.p0.z) / soft, 0.0, 1.0);
        let ml = min(
            clamp((h.z - u.p0.w) / soft, 0.0, 1.0),
            clamp((u.p1.x - h.z) / soft, 0.0, 1.0),
        );
        key = mh * ms * ml;
    }
    textureStore(dst, p, vec4(key, 0.0, 0.0, 0.0));
}

// Exact order-statistic median filter on the HSL Secondary's [0, 1] key (red channel), blended
// toward the median by `u.p0.x` (`denoise`) over radius `u.a.x` (`r`).
// Uses a 3-pass coarse-to-fine 16-bin radix histogram (16^3 = 4096 bins, <= 1/8192 max error,
// O(1) registers for arbitrary radius) with single-pass early exit on uniform/binary regions.
@compute @workgroup_size(16, 16)
fn hsl_denoise(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let size = vec2<i32>(textureDimensions(src));
    let r = i32(u.a.x);
    let x0 = max(0, p.x - r);
    let x1 = min(size.x - 1, p.x + r);
    let y0 = max(0, p.y - r);
    let y1 = min(size.y - 1, p.y + r);
    let total = u32((x1 - x0 + 1) * (y1 - y0 + 1));
    let mid_rank = total / 2u;
    let center = clamp(textureLoad(src, p, 0).x, 0.0, 1.0);

    var lo = 0.0;
    var hi = 1.0;
    var med = center;
    var resolved = false;

    for (var pass_i = 0u; pass_i < 3u; pass_i++) {
        var bins = array<u32, 16>(
            0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
            0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
        );
        let span = max(hi - lo, 1e-12);
        let inv_span = 16.0 / span;
        var less = 0u;
        var zeros = 0u;
        var ones = 0u;
        var vmin = 1.0;
        var vmax = 0.0;
        var in_lo = 1.0;
        var in_hi = 0.0;
        for (var yy = y0; yy <= y1; yy++) {
            for (var xx = x0; xx <= x1; xx++) {
                let v = clamp(textureLoad(src, vec2<i32>(xx, yy), 0).x, 0.0, 1.0);
                if pass_i == 0u {
                    vmin = min(vmin, v);
                    vmax = max(vmax, v);
                    if v <= 0.0 { zeros += 1u; }
                    if v >= 1.0 { ones += 1u; }
                }
                if v < lo {
                    less += 1u;
                } else if v < hi || (hi >= 1.0 && v <= 1.0) {
                    let b = min(u32((v - lo) * inv_span), 15u);
                    bins[b] += 1u;
                    in_lo = min(in_lo, v);
                    in_hi = max(in_hi, v);
                }
            }
        }
        if pass_i == 0u {
            if vmax - vmin <= 1e-6 {
                med = vmin;
                resolved = true;
                break;
            }
            if zeros > mid_rank {
                med = 0.0;
                resolved = true;
                break;
            }
            if total - ones <= mid_rank {
                med = 1.0;
                resolved = true;
                break;
            }
        }
        if less > mid_rank {
            med = lo;
            resolved = true;
            break;
        }
        var acc = less;
        var chosen = 16u;
        for (var b = 0u; b < 16u; b++) {
            let next_acc = acc + bins[b];
            if next_acc > mid_rank {
                chosen = b;
                break;
            }
            acc = next_acc;
        }
        if chosen == 16u {
            med = hi;
            resolved = true;
            break;
        }
        let step = span / 16.0;
        let next_lo = lo + f32(chosen) * step;
        let next_hi = select(lo + f32(chosen + 1u) * step, hi, chosen == 15u);
        lo = next_lo;
        hi = next_hi;
        if hi - lo <= 1e-5 || (in_hi >= in_lo && in_hi - in_lo <= 1e-5) {
            let clamped_lo = select(lo, max(lo, in_lo), in_hi >= in_lo);
            let clamped_hi = select(hi, min(hi, in_hi), in_hi >= in_lo);
            med = 0.5 * (clamped_lo + clamped_hi);
            resolved = true;
            break;
        }
    }
    if !resolved {
        med = 0.5 * (lo + hi);
    }
    let out_m = center + (med - center) * u.p0.x;
    textureStore(dst, p, vec4(out_m, 0.0, 0.0, 0.0));
}

// What it does inside its key (aux). a.x which mask it shows, 0 for none. p0: temperature, tint,
// saturation, hue shift.
@compute @workgroup_size(16, 16)
fn hsl_apply(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    if c.a <= 1e-6 {
        textureStore(dst, p, c);
        return;
    }
    let m = textureLoad(aux, p, 0).x;
    let v = clamp(enc3(c.rgb / c.a), vec3(0.0), vec3(1.0));
    var out: vec3<f32>;
    switch u.a.x {
        case 1u: {
            let g = rgb_to_hsl(v).z;
            out = g + (v - g) * m;
        }
        case 2u: {
            out = v * m;
        }
        case 3u: {
            out = vec3(m);
        }
        default: {
            var hh = rgb_to_hsl(v);
            hh.x = fract(hh.x + u.p0.w);
            hh.y = clamp(hh.y * u.p0.z, 0.0, 1.0);
            var moved = hsl_to_rgb(hh);
            moved.x *= 1.0 + 0.25 * u.p0.x;
            moved.z *= 1.0 - 0.25 * u.p0.x;
            moved.y *= 1.0 - 0.2 * u.p0.y;
            out = v + (moved - v) * m;
        }
    }
    textureStore(dst, p, vec4(dec3(out) * c.a, c.a));
}

// ---------------------------------------------------------------------------------------------
// `add_grain` of `noise.rs`, on what `encode_kept` makes.

fn fade(t: f32) -> f32 {
    return t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
}

fn lattice(ix: i32, iy: i32, iz: i32, seed: u32) -> f32 {
    var h = (u32(ix) * 0x27d4eb2du) ^ (u32(iy) * 0x165667b1u) ^ (u32(iz) * 0x9e3779b9u)
        ^ (seed * 0x85ebca6bu);
    h ^= h >> 15u;
    h *= 0x2c1b3c6du;
    h ^= h >> 12u;
    h *= 0x297a2d39u;
    h ^= h >> 15u;
    return f32(h & 0xffffu) / 65535.0;
}

fn value_noise(x: f32, y: f32, z: f32, seed: u32) -> f32 {
    let x0 = floor(x);
    let y0 = floor(y);
    let z0 = floor(z);
    let fx = fade(x - x0);
    let fy = fade(y - y0);
    let fz = fade(z - z0);
    let ix = i32(x0);
    let iy = i32(y0);
    let iz = i32(z0);
    let c00 = lattice(ix, iy, iz, seed) + (lattice(ix + 1, iy, iz, seed) - lattice(ix, iy, iz, seed)) * fx;
    let c10 = lattice(ix, iy + 1, iz, seed)
        + (lattice(ix + 1, iy + 1, iz, seed) - lattice(ix, iy + 1, iz, seed)) * fx;
    let c01 = lattice(ix, iy, iz + 1, seed)
        + (lattice(ix + 1, iy, iz + 1, seed) - lattice(ix, iy, iz + 1, seed)) * fx;
    let c11 = lattice(ix, iy + 1, iz + 1, seed)
        + (lattice(ix + 1, iy + 1, iz + 1, seed) - lattice(ix, iy + 1, iz + 1, seed)) * fx;
    let a = c00 + (c10 - c00) * fy;
    let b = c01 + (c11 - c01) * fy;
    return a + (b - a) * fz;
}

fn grain_step(e0: f32, e1: f32, x: f32) -> f32 {
    if abs(e1 - e0) < 1e-9 {
        return select(1.0, 0.0, x < e0);
    }
    let t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

fn grain_blend(c: vec3<f32>, n: vec3<f32>) -> vec3<f32> {
    var o: vec3<f32>;
    switch u.a.x {
        case 1u: {
            o = c * (vec3(1.0) + n);
        }
        case 2u: {
            o = c + n;
        }
        case 3u: {
            o = vec3(1.0) - (vec3(1.0) - c) * (vec3(1.0) - abs(n));
        }
        case 4u: {
            o = c + n * 4.0 * c * (vec3(1.0) - c);
        }
        default: {
            o = c + n * (vec3(1.0) - 0.5 * c);
        }
    }
    return max(o, vec3(0.0));
}

// a.x the blending mode, a.y whether one plane does for all three; b.xyz each plane's seed. p0: what
// each channel's grain is multiplied by, and the aspect ratio; p1: each channel's grain size, and the
// grain's time; p2: shadows, midtones, highlights, midpoint; p3.x: saturation.
@compute @workgroup_size(16, 16)
fn add_grain(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let at = vec2<i32>(id.xy);
    let px = textureLoad(src, at, 0);
    if px.a <= 0.0 {
        textureStore(dst, at, px);
        return;
    }
    var c = vec3(0.0);
    if px.a > 1e-6 {
        c = px.rgb / px.a;
    }
    let l = clamp(0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b, 0.0, 1.0);
    let mid = u.p2.w;
    let s = 1.0 - grain_step(0.0, mid, l);
    let hi = grain_step(mid, 1.0, l);
    let weight = u.p2.x * s + u.p2.y * (1.0 - s - hi) + u.p2.z * hi;
    let x = f32(id.x);
    let y = f32(id.y);
    let aspect = u.p0.w;
    let frame = u.p1.w;
    var g: vec3<f32>;
    if u.a.y != 0u {
        g = vec3(value_noise(x / (u.p1.x * aspect), y / u.p1.x, frame, u.b.x) - 0.5);
    } else {
        g = vec3(
            value_noise(x / (u.p1.x * aspect), y / u.p1.x, frame, u.b.x) - 0.5,
            value_noise(x / (u.p1.y * aspect), y / u.p1.y, frame, u.b.y) - 0.5,
            value_noise(x / (u.p1.z * aspect), y / u.p1.z, frame, u.b.z) - 0.5,
        );
        let gm = (g.x + g.y + g.z) / 3.0;
        g = gm + (g - gm) * u.p3.x;
    }
    let o = grain_blend(c, g * u.p0.xyz * weight);
    textureStore(dst, at, vec4(o * px.a, px.a));
}

// ---------------------------------------------------------------------------------------------
// What moves a picture's pixels: `distort.rs`.

// `keying::key_cleaner`, on what `encode_kept` makes. a.x: whether aux has the picture blurred, the
// colors around each pixel; p0: how far a soft edge's color goes toward them, and the matte's
// contrast.
@compute @workgroup_size(16, 16)
fn key_clean(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(src, p, 0);
    var c = vec3(0.0);
    if px.a > 1e-6 { c = px.rgb / px.a; }
    if u.a.x != 0u && px.a > 1e-4 && px.a < 0.999 {
        let e = textureLoad(aux, p, 0);
        if e.a > 1e-4 {
            c += (e.rgb / e.a - c) * (u.p0.x * (1.0 - px.a));
        }
    }
    var a = clamp((px.a - 0.5) * u.p0.y + 0.5, 0.0, 1.0);
    if px.a <= 1e-6 { a = 0.0; }
    if u.a.y != 0u {
        a = px.a;
    }
    textureStore(dst, p, vec4(c * a, a));
}

// Second pass of `keying::key_cleaner` when `reduceChatter` is enabled: replaces alpha using the
// blurred matte in `aux.a` (`((blur_a - 0.5) * 1.5 + 0.5)`), then applies `alphaContrast` (`u.p0.y`).
@compute @workgroup_size(16, 16)
fn key_clean_chatter(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(src, p, 0);
    if px.a <= 1e-6 {
        textureStore(dst, p, vec4(0.0));
        return;
    }
    let c = px.rgb / px.a;
    let chattered = clamp((textureLoad(aux, p, 0).a - 0.5) * 1.5 + 0.5, 0.0, 1.0);
    let a = clamp((chattered - 0.5) * u.p0.y + 0.5, 0.0, 1.0);
    textureStore(dst, p, vec4(c * a, a));
}

// `matte::simple_choker` erosion (a.y == 0) or spread/dilation (a.y != 0): `util::morph_frac`'s
// two radii at once (a.x in .r, a.x + 1 in .g). Erosion clamps at edges; dilation pads transparent
// zeros outside the picture (matching CPU `b.pad((-c).ceil() + 1)`).
@compute @workgroup_size(16, 16)
fn choke_rows(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let w = i32(textureDimensions(src).x);
    let r = i32(u.a.x);
    let dilate = u.a.y != 0u;
    var best = select(vec2(1e30), vec2(-1e30), dilate);
    for (var d = -r - 1; d <= r + 1; d++) {
        let sx = p.x + d;
        var a = 0.0;
        if dilate {
            if sx >= 0 && sx < w {
                a = textureLoad(src, vec2(sx, p.y), 0).a;
            }
            best.y = max(best.y, a);
            if abs(d) <= r { best.x = max(best.x, a); }
        } else {
            a = textureLoad(src, vec2(clamp(sx, 0, w - 1), p.y), 0).a;
            best.y = min(best.y, a);
            if abs(d) <= r { best.x = min(best.x, a); }
        }
    }
    textureStore(dst, p, vec4(best, 0.0, 0.0));
}

// The same down a column, of what `choke_rows` made.
@compute @workgroup_size(16, 16)
fn choke_columns(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let h = i32(textureDimensions(src).y);
    let r = i32(u.a.x);
    let dilate = u.a.y != 0u;
    var best = select(vec2(1e30), vec2(-1e30), dilate);
    for (var d = -r - 1; d <= r + 1; d++) {
        let sy = p.y + d;
        if dilate {
            var m = vec2(0.0);
            if sy >= 0 && sy < h {
                m = textureLoad(src, vec2(p.x, sy), 0).xy;
            }
            best.y = max(best.y, m.y);
            if abs(d) <= r { best.x = max(best.x, m.x); }
        } else {
            let m = textureLoad(src, vec2(p.x, clamp(sy, 0, h - 1)), 0).xy;
            best.y = min(best.y, m.y);
            if abs(d) <= r { best.x = min(best.x, m.x); }
        }
    }
    textureStore(dst, p, vec4(best, 0.0, 0.0));
}

// Color fill for `matte::simple_choker` spread (`c < 0`) on encoded pictures (`src` = encoded,
// `aux` = gaussian_blur(encoded, 3.0)): outputs straight RGB in `.rgb` (from `src` where `a > 1e-4`,
// else from `aux`) and original alpha in `.a`, matching `util::set_alpha`.
@compute @workgroup_size(16, 16)
fn choke_fill(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(src, p, 0);
    var c = vec3(0.0);
    if px.a > 1e-4 {
        c = px.rgb / px.a;
    } else {
        let f = textureLoad(aux, p, 0);
        if f.a > 1e-6 {
            c = f.rgb / f.a;
        }
    }
    textureStore(dst, p, vec4(c, px.a));
}

// The picture with its matte drawn in (`util::set_alpha`), there and back in the one pass. a.y:
// whether it is drawn in; a.z: whether the matte is shown in place of the picture; a.w: 1 when
// `src` already holds straight encoded RGB from `choke_fill`; p0.x: how far between the two
// morphologies in aux.
@compute @workgroup_size(16, 16)
fn choke_put(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let prefilled = u.a.w != 0u;
    var px = textureLoad(src, p, 0);
    if !prefilled {
        px = kept_in(px);
    }
    if u.a.y != 0u {
        let m = textureLoad(aux, p, 0).xy;
        let to = clamp(m.x + (m.y - m.x) * u.p0.x, 0.0, 1.0);
        var c = vec3(0.0);
        if prefilled {
            c = px.rgb;
        } else if px.a > 1e-6 {
            c = px.rgb / px.a;
        }
        px = vec4(c * to, to);
    } else if prefilled {
        px = vec4(px.rgb * px.a, px.a);
    }
    if u.a.z != 0u {
        let a = clamp(px.a, 0.0, 1.0);
        px = vec4(a, a, a, 1.0);
    }
    textureStore(dst, p, kept_out(px));
}

// `distort2::optics_compensation`, on what `encode_kept` makes. a.x: whether it takes a lens's curve
// out; p0: its center, how much the result is scaled, and its focal length; p1: how far from the
// center its field of view is measured to, and half that field.
// By hand, as `lens` is and for its reason.
@compute @workgroup_size(16, 16)
fn optics(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let at = vec2<f32>(id.xy) + 0.5;
    let d = at - u.p0.xy;
    let r = length(d) * u.p0.z;
    if r < 1e-9 {
        textureStore(dst, p, sample(at.x, at.y));
        return;
    }
    var rs = 0.0;
    if u.a.x != 0u {
        rs = atan(r / u.p0.w) / u.p1.y * u.p1.x;
    } else {
        let th = r / u.p1.x * u.p1.y;
        if th >= 0.5 * HALF_TURN - 1e-4 {
            textureStore(dst, p, vec4(0.0));
            return;
        }
        rs = u.p0.w * tan(th);
    }
    let read = u.p0.xy + d * (rs / r * u.p0.z);
    textureStore(dst, p, sample(read.x, read.y));
}

// The view of a 360° frame a pixel is in, as `immersive::per_view` cuts them: the whole frame, the
// halves of one over another (1), or of one beside another (2). Its left, top, width, and height.
fn view_of(p: vec2<i32>, cut: u32) -> vec4<i32> {
    let size = vec2<i32>(textureDimensions(src));
    if cut == 1u && size.y >= 2 {
        let half = size.y / 2;
        if p.y < half { return vec4(0, 0, size.x, half); }
        return vec4(0, half, size.x, size.y - half);
    }
    if cut == 2u && size.x >= 2 {
        let half = size.x / 2;
        if p.x < half { return vec4(0, 0, half, size.y); }
        return vec4(half, 0, size.x - half, size.y);
    }
    return vec4(0, 0, size.x, size.y);
}

// `immersive::sample_wrap` in a view: bilinear, going round across and held at the top and bottom.
fn sample_round(view: vec4<i32>, x: f32, y: f32) -> vec4<f32> {
    let fx = x - 0.5;
    let fy = clamp(y - 0.5, 0.0, f32(view.w - 1));
    let x0 = floor(fx);
    let y0 = floor(fy);
    let t = vec2(fx - x0, fy - y0);
    let xa = ((i32(x0) % view.z) + view.z) % view.z;
    let xb = (xa + 1) % view.z;
    let ya = clamp(i32(y0), 0, view.w - 1);
    let yb = min(ya + 1, view.w - 1);
    let o = view.xy;
    let a = textureLoad(src, o + vec2(xa, ya), 0);
    let b = textureLoad(src, o + vec2(xb, ya), 0);
    let c = textureLoad(src, o + vec2(xa, yb), 0);
    let d = textureLoad(src, o + vec2(xb, yb), 0);
    let top = a + (b - a) * t.x;
    let bottom = c + (d - c) * t.x;
    return top + (bottom - top) * t.y;
}

// `Image::sample_bilinear_clamped` in a view.
fn sample_held(view: vec4<i32>, x: f32, y: f32) -> vec4<f32> {
    let f = clamp(vec2(x, y) - 0.5, vec2(0.0), vec2<f32>(view.zw - 1));
    let p0 = vec2<i32>(f);
    let p1 = min(p0 + 1, view.zw - 1);
    let t = f - vec2<f32>(p0);
    let o = view.xy;
    let a = textureLoad(src, o + p0, 0);
    let b = textureLoad(src, o + vec2(p1.x, p0.y), 0);
    let c = textureLoad(src, o + vec2(p0.x, p1.y), 0);
    let d = textureLoad(src, o + p1, 0);
    let top = a + (b - a) * t.x;
    let bottom = c + (d - c) * t.x;
    return top + (bottom - top) * t.y;
}

const HALF_TURN: f32 = 3.14159265358979;

// The way a pixel of a view looks on the sphere: across is around it, down is from pole to pole
// (`immersive::px_to_lonlat` and `dir`), with `share` of the sphere across and down the view.
fn way_of(p: vec2<i32>, view: vec4<i32>, share: vec2<f32>) -> vec3<f32> {
    let at = vec2<f32>(p - view.xy) + 0.5;
    let lon = (at.x / f32(view.z) - 0.5) * 2.0 * HALF_TURN * share.x;
    let lat = (0.5 - at.y / f32(view.w)) * HALF_TURN * share.y;
    return vec3(cos(lat) * sin(lon), sin(lat), cos(lat) * cos(lon));
}

// `immersive`'s projection and its turning of the sphere. a.x: the frame's layout; p0, p1, p2: the
// rows of what a way is turned by, and in p0.w and p1.w how much of the sphere the frame holds
// across and down.
// By hand, not from `kerf_kernel`: the CPU works out in 64 bits where a pixel comes from, which WGSL
// has not got, so no one source could draw what the reference draws.
@compute @workgroup_size(16, 16)
fn sphere(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let view = view_of(p, u.a.x);
    let way = way_of(p, view, vec2(u.p0.w, u.p1.w));
    let d = vec3(dot(u.p0.xyz, way), dot(u.p1.xyz, way), dot(u.p2.xyz, way));
    let lon = atan2(d.x, d.z);
    // The CPU's arcsine, said so that 32 bits keep it near a pole, where an arcsine loses half its
    // digits.
    let lat = atan2(d.y, length(d.xz));
    let x = (lon / (2.0 * HALF_TURN) + 0.5) * f32(view.z);
    let y = (0.5 - lat / HALF_TURN) * f32(view.w);
    textureStore(dst, p, sample_round(view, x, y));
}

// `immersive`'s flat picture on the sphere. a.x: the frame's layout; p0, p1, p2: the rows of what a
// way is turned by; p0.w: the tangent of half the picture's width; p1.w: its feather.
// By hand, for `sphere`'s reason.
@compute @workgroup_size(16, 16)
fn plane_to_sphere(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let view = view_of(p, u.a.x);
    let way = way_of(p, view, vec2(1.0));
    let d = vec3(dot(u.p0.xyz, way), dot(u.p1.xyz, way), dot(u.p2.xyz, way));
    var out = vec4(0.0);
    if d.z > 1e-6 {
        let tx = u.p0.w;
        let ty = tx * f32(view.w) / f32(view.z);
        let at = vec2(d.x / d.z / tx, -d.y / d.z / ty);
        if abs(at.x) <= 1.0 && abs(at.y) <= 1.0 {
            out = sample_held(view, (at.x + 1.0) / 2.0 * f32(view.z), (at.y + 1.0) / 2.0 * f32(view.w));
            if u.p1.w > 0.0 {
                let edge = 1.0 - max(abs(at.x), abs(at.y));
                let t = clamp(edge / max(u.p1.w, 1e-6), 0.0, 1.0);
                out *= t * t * (3.0 - 2.0 * t);
            }
        }
    }
    textureStore(dst, p, out);
}

// The lens distortion in `effects`. p0: its center, half of the picture's diagonal, and its curvature.
// By hand, not from `kerf_kernel`: the CPU works out in 64 bits where a pixel comes from, which WGSL
// has not got, so no one source could draw what the reference draws.
@compute @workgroup_size(16, 16)
fn lens(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let d = (vec2<f32>(id.xy) + 0.5 - u.p0.xy) / u.p0.z;
    let at = u.p0.xy + d * (1.0 - u.p0.w * dot(d, d)) * u.p0.z;
    textureStore(dst, vec2<i32>(id.xy), sample(at.x, at.y));
}

// `distort::mosaic`, its blocks: a picture with a pixel to each, read from the middle of each in
// `src`. p0.xy: a block's width and height.
// By hand, not from `kerf_kernel`: it reads a second, smaller picture at whole-number places, a block to
// a pixel, which `Num` has no way to say.
@compute @workgroup_size(16, 16)
fn mosaic_blocks(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let at = (vec2<f32>(id.xy) + 0.5) * u.p0.xy;
    textureStore(dst, vec2<i32>(id.xy), bilinear_clamped(src, at.x, at.y));
}

// `distort::mosaic`, each pixel from its block in `aux`, as `mosaic_blocks` made them, and with
// softness toward what lies between the blocks. p0.xy: a block's width and height; p0.z: softness.
@compute @workgroup_size(16, 16)
fn mosaic(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let blocks = vec2<i32>(textureDimensions(aux));
    let xy = vec2<f32>(id.xy);
    let block = min(vec2<i32>(xy / u.p0.xy), blocks - 1);
    var out = textureLoad(aux, block, 0);
    if u.p0.z > 0.0 {
        let at = (xy + 0.5) / u.p0.xy;
        out += (bilinear_clamped(aux, at.x, at.y) - out) * u.p0.z;
    }
    textureStore(dst, vec2<i32>(id.xy), out);
}

// ---------------------------------------------------------------------------------------------
// The color effects kept from EffectCraft (`kerf-raster-fx`), each on a pixel as `kept_in` makes one
// and back as `kept_out` takes one, in the one pass: the CPU makes a picture of each on the way.

// An effect that changes nothing as set still goes there and back.
@compute @workgroup_size(16, 16)
fn kept_through(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    textureStore(dst, p, kept_out(kept_in(textureLoad(src, p, 0))));
}

// `color_fx::photo_filter`, whose arithmetic `photo_filter_px` is written out from `kerf_kernel`, as
// `unmult_px` and the three of `cineon` are. p0: the filter's color, and its density; p1.x: 1 to keep
// each pixel's brightness.
@compute @workgroup_size(16, 16)
fn photo_filter(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    textureStore(dst, p, kept_out(photo_filter_px(kept_in(textureLoad(src, p, 0)))));
}

// `keying2::unmult`. p0: 1 for a white background, where a pixel begins to show, over how much more
// it shows whole, and 1 to take the background back out of it; p1.x: 1 to clip what comes of that.
@compute @workgroup_size(16, 16)
fn unmult(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    textureStore(dst, p, kept_out(unmult_px(kept_in(textureLoad(src, p, 0)))));
}

// `color::cineon`, on the picture as it is. a.x: which way it converts; p0: the black and the white
// point as 10-bit codes, and the two inside; p1: gamma, rolloff, and what its points take from every
// value.
@compute @workgroup_size(16, 16)
fn cineon(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let c = textureLoad(src, p, 0);
    var out: vec4<f32>;
    switch u.a.x {
        case 0u: {
            out = cineon_to_linear_px(c);
        }
        case 1u: {
            out = cineon_to_log_px(c);
        }
        default: {
            out = cineon_log_px(c);
        }
    }
    textureStore(dst, p, out);
}

const CURVE_STEPS: i32 = 1024;

// `Curve::eval` of the curve `which` of Curves: master, red, green, blue, alpha. aux holds them: its
// first row a step of the first four to a pixel, its second of alpha, and in its third and fourth
// each curve's first and last point with the slope it goes on by past it. a.x: which have a curve.
fn curve_of(which: u32, x: f32) -> f32 {
    if (u.a.x & (1u << which)) == 0u {
        return x;
    }
    if x < 0.0 || x > 1.0 {
        let end = textureLoad(aux, vec2<i32>(i32(which), select(3, 2, x < 0.0)), 0);
        return end.y + (x - end.x) * end.z;
    }
    let f = x * f32(CURVE_STEPS);
    let i = min(i32(f), CURVE_STEPS - 1);
    let row = i32(which / 4u);
    let lo = textureLoad(aux, vec2(i, row), 0)[which % 4u];
    let hi = textureLoad(aux, vec2(i + 1, row), 0)[which % 4u];
    return lo + (hi - lo) * (f - f32(i));
}

// `color2::curves`.
// By hand, not from `kerf_kernel`: a curve is a table read at a whole-number place, and `Num` reads
// none.
@compute @workgroup_size(16, 16)
fn curves(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let px = kept_in(textureLoad(src, p, 0));
    var out = px;
    if px.a <= 0.0 {
        // Only the alpha curve gives what has none any.
        let a = curve_of(4u, 0.0);
        if a > 0.0 {
            out = vec4(0.0, 0.0, 0.0, clamp(a, 0.0, 1.0));
        }
    } else {
        let c = px.rgb / px.a;
        let o = vec3(
            curve_of(1u, curve_of(0u, c.r)),
            curve_of(2u, curve_of(0u, c.g)),
            curve_of(3u, curve_of(0u, c.b)),
        );
        let a = clamp(curve_of(4u, px.a), 0.0, 1.0);
        out = vec4(o * a, a);
    }
    textureStore(dst, p, kept_out(out));
}

// `f32::rem_euclid` by a number above 0.
fn rem_euclid(x: f32, by: f32) -> f32 {
    return x - by * floor(x / by);
}

fn adjust_sat(s: f32, by: f32) -> f32 {
    if by >= 0.0 {
        return s + (1.0 - s) * by * min(s, 1.0);
    }
    return s * (1.0 + by);
}

fn adjust_light(l: f32, by: f32) -> f32 {
    if by >= 0.0 {
        return l + (1.0 - l) * by;
    }
    return l * (1.0 + by);
}

// `HueRange::weight`: how much the hue `h`, in degrees, is in a range that starts and ends at
// `range.xy`, with the falloffs `range.zw` before and after it.
fn hue_weight(range: vec4<f32>, h: f32) -> f32 {
    let width = rem_euclid(range.y - range.x, 360.0);
    let d = rem_euclid(h - range.x, 360.0);
    if d <= width {
        return 1.0;
    }
    var after = 0.0;
    if range.w > 0.0 {
        after = 1.0 - (d - width) / range.w;
    }
    var before = 0.0;
    if range.z > 0.0 {
        before = 1.0 - (360.0 - d) / range.z;
    }
    return clamp(max(after, before), 0.0, 1.0);
}

// `color_fx::hue_saturation`. a.x: colorize; a.y: how many ranges are set, a row of aux to each: where
// it starts and ends and its two falloffs, then its hue, saturation, and lightness. p0: the master's
// hue, saturation, and lightness; p1: the hue, saturation, and lightness it colorizes by.
// By hand, not from `kerf_kernel`: `Num` has no remainder to turn a hue by, and each range is taken or
// passed over by the pixel's own hue, which it could only say by working every one out.
@compute @workgroup_size(16, 16)
fn hue_saturation(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let px = kept_in(textureLoad(src, p, 0));
    if px.a <= 0.0 {
        textureStore(dst, p, kept_out(px));
        return;
    }
    let hsl = rgb_to_hsl(px.rgb / px.a);
    var to: vec3<f32>;
    if u.a.x != 0u {
        let l = hsl.z + u.p1.z * select(hsl.z, 1.0 - hsl.z, u.p1.z > 0.0);
        to = vec3(u.p1.x, u.p1.y, clamp(l, 0.0, 1.0));
    } else {
        var h = hsl.x + u.p0.x;
        var s = adjust_sat(hsl.y, u.p0.y);
        var l = adjust_light(hsl.z, u.p0.z);
        for (var r = 0; r < i32(u.a.y); r++) {
            let by = textureLoad(aux, vec2(1, r), 0);
            let w = hue_weight(textureLoad(aux, vec2(0, r), 0), hsl.x * 360.0) * min(hsl.y * 20.0, 1.0);
            if w > 0.0 {
                h += by.x * w;
                s = adjust_sat(clamp(s, 0.0, 1.0), by.y * w);
                l = adjust_light(l, by.z * w);
            }
        }
        to = vec3(h, clamp(s, 0.0, 1.0), l);
    }
    let rgb = hsl_to_rgb(vec3(rem_euclid(to.x, 1.0), to.y, to.z));
    textureStore(dst, p, kept_out(vec4(rgb * px.a, px.a)));
}

// `keying::advanced_spill`, told its key. a.x: which of red, green, and blue the key is most of; p0:
// how much is taken, how far toward the other two's mean the limit is, how much of what is taken
// comes back as light, and the key's hue; p1: how near that hue a pixel's has to be, how much color
// goes with the spill, and how much comes back as neutral light.
// By hand, not from `kerf_kernel`: which channel it takes from is told it, an index `Num` has not.
@compute @workgroup_size(16, 16)
fn spill(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let px = kept_in(textureLoad(src, p, 0));
    if px.a <= 0.0 {
        textureStore(dst, p, kept_out(px));
        return;
    }
    var c = px.rgb / px.a;
    var near = 1.0;
    if u.p1.x < 1.0 {
        let apart = abs(rgb_to_hsl(c).x - u.p0.w);
        near = clamp(1.0 - min(apart, 1.0 - apart) / max(u.p1.x * 0.5, 1e-4), 0.0, 1.0);
    }
    let key = i32(u.a.x);
    let one = c[(key + 1) % 3];
    let other = c[(key + 2) % 3];
    let most = max(one, other);
    let limit = most + (0.5 * (one + other) - most) * u.p0.y;
    let taken = max(c[key] - limit, 0.0) * u.p0.x * near;
    c[key] -= taken;
    let weights = vec3(0.2126, 0.7152, 0.0722);
    c += taken * weights[key] * u.p0.z + taken * u.p1.z / 3.0;
    if u.p1.y > 0.0 && taken > 0.0 {
        let l = luma(c);
        c += (l - c) * min(u.p1.y * min(taken * 4.0, 1.0), 1.0);
    }
    textureStore(dst, p, kept_out(vec4(c * px.a, px.a)));
}

// `color2::selective_color`. a.x: 1 when what it takes is by how much ink there is; aux: a pixel to
// each of its nine ranges, with the cyan, magenta, yellow, and black it takes from that range.
// By hand, not from `kerf_kernel`: its ranges go by which channel is the largest and which the
// smallest, an order `Num` has no way to keep.
@compute @workgroup_size(16, 16)
fn selective_color(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let px = kept_in(textureLoad(src, p, 0));
    if px.a <= 0.0 {
        textureStore(dst, p, kept_out(px));
        return;
    }
    let c = px.rgb / px.a;
    // `sc_weights`: the first of the largest and the last of the smallest, as a sort that keeps
    // equals in their order finds them.
    let k = clamp(c, vec3(0.0), vec3(1.0));
    var hi = 0;
    if k.g > k[hi] { hi = 1; }
    if k.b > k[hi] { hi = 2; }
    var lo = 2;
    if k.g < k[lo] { lo = 1; }
    if k.r < k[lo] { lo = 0; }
    let most = k[hi];
    let least = k[lo];
    let middle = k[3 - hi - lo];
    var w = array<f32, 9>(0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    // Reds, greens, and blues by the largest; cyans, magentas, and yellows by the smallest.
    w[hi * 2] = most - middle;
    w[(lo * 2 + 3) % 6] = middle - least;
    w[6] = max((least - 0.5) * 2.0, 0.0);
    w[8] = max((0.5 - most) * 2.0, 0.0);
    w[7] = clamp(1.0 - (abs(most - 0.5) + abs(least - 0.5)), 0.0, 1.0);
    var o = c;
    for (var r = 0; r < 9; r++) {
        if w[r] <= 0.0 {
            continue;
        }
        let take = textureLoad(aux, vec2(r, 0), 0);
        var delta = take.xyz + take.w;
        if u.a.x != 0u {
            delta *= max(1.0 - c, vec3(0.0));
        }
        o -= w[r] * delta;
    }
    textureStore(dst, p, kept_out(vec4(max(o, vec3(0.0)) * px.a, px.a)));
}

fn vfx_load_clamped(x: i32, y: i32, size: vec2<i32>) -> vec4<f32> {
    return textureLoad(src, vec2(clamp(x, 0, size.x - 1), clamp(y, 0, size.y - 1)), 0);
}

// Exact branchless 9-element median sorting network.
fn vfx_median9(v0_i: f32, v1_i: f32, v2_i: f32, v3_i: f32, v4_i: f32, v5_i: f32, v6_i: f32, v7_i: f32, v8_i: f32) -> f32 {
    var a = v0_i; var b = v1_i; var c = v2_i;
    var d = v3_i; var e = v4_i; var f = v5_i;
    var g = v6_i; var h = v7_i; var i = v8_i;
    var lo = 0.0; var hi = 0.0;
    lo = min(a, b); hi = max(a, b); a = lo; b = hi;
    lo = min(b, c); hi = max(b, c); b = lo; c = hi;
    lo = min(a, b); hi = max(a, b); a = lo; b = hi;

    lo = min(d, e); hi = max(d, e); d = lo; e = hi;
    lo = min(e, f); hi = max(e, f); e = lo; f = hi;
    lo = min(d, e); hi = max(d, e); d = lo; e = hi;

    lo = min(g, h); hi = max(g, h); g = lo; h = hi;
    lo = min(h, i); hi = max(h, i); h = lo; i = hi;
    lo = min(g, h); hi = max(g, h); g = lo; h = hi;

    a = max(a, max(d, g));
    c = min(c, min(f, i));
    lo = min(b, e); hi = max(b, e); b = lo; e = hi;
    lo = min(e, h); hi = max(e, h); e = lo; h = hi;
    lo = min(b, e); hi = max(b, e); b = lo; e = hi;

    lo = min(a, e); hi = max(a, e); a = lo; e = hi;
    lo = min(e, c); hi = max(e, c); e = lo; c = hi;
    return max(a, e);
}

// `blur2::bilateral` on an already-encoded kept picture (`encode_kept -> bilateral -> decode_kept`).
// a.x: ri (ceil(r)), a.y: stride, a.z: colorize (1 = color, 0 = luma grayscale).
// p0: [r*r + 0.5, sig_s2, sig_r2, 0.0].
@compute @workgroup_size(16, 16)
fn bilateral(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let size = vec2<i32>(textureDimensions(src));
    let p = vec2<i32>(id.xy);
    let ri = i32(u.a.x);
    let stride = max(1, i32(u.a.y));
    let r2_lim = u.p0.x;
    let inv_s2 = 1.0 / u.p0.y;
    let inv_r2 = 1.0 / u.p0.z;
    let c = textureLoad(src, p, 0);
    var acc = vec4(0.0);
    var wsum = 0.0;
    for (var dy = -ri; dy <= ri; dy += stride) {
        for (var dx = -ri; dx <= ri; dx += stride) {
            let d2 = f32(dx * dx + dy * dy);
            if d2 <= r2_lim {
                let q = vfx_load_clamped(p.x + dx, p.y + dy, size);
                let diff = q - c;
                let dc = dot(diff, diff);
                let w = exp(-d2 * inv_s2 - dc * inv_r2);
                if w > 0.0 {
                    acc += q * w;
                    wsum += w;
                }
            }
        }
    }
    var out = select(c, acc / wsum, wsum > 0.0);
    if u.a.z == 0u && out.a > 1e-6 {
        let l = luma(out.rgb / out.a);
        out = vec4(l * out.a, l * out.a, l * out.a, out.a);
    }
    textureStore(dst, p, out);
}

// Exact adaptive 4-pass 16-bin radix order-statistic median for arbitrary float channel `ch`.
fn vfx_median_chan(p: vec2<i32>, size: vec2<i32>, r: i32, ch: i32) -> f32 {
    var valid_count = 0u;
    var vmin = 1e30;
    var vmax = -1e30;
    for (var dy = -r; dy <= r; dy++) {
        for (var dx = -r; dx <= r; dx++) {
            let v = vfx_load_clamped(p.x + dx, p.y + dy, size)[ch];
            if v == v {
                valid_count += 1u;
                vmin = min(vmin, v);
                vmax = max(vmax, v);
            }
        }
    }
    if valid_count == 0u {
        return 0.0;
    }
    let mid_rank = valid_count / 2u;
    if !(vmax > vmin) || (vmax - vmin) <= 1e-6 * max(1.0, abs(vmin)) {
        return vmin;
    }
    var lo = vmin;
    var hi = vmax;
    var hi_incl = true;
    for (var pass_i = 0u; pass_i < 4u; pass_i++) {
        let span = hi - lo;
        if span <= 1e-6 * max(1.0, abs(lo)) {
            return 0.5 * (lo + hi);
        }
        let inv_span = 16.0 / span;
        var bins = array<u32, 16>(
            0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
            0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
        );
        var less = 0u;
        for (var dy = -r; dy <= r; dy++) {
            for (var dx = -r; dx <= r; dx++) {
                let v = vfx_load_clamped(p.x + dx, p.y + dy, size)[ch];
                if v < lo {
                    less += 1u;
                } else if v < hi || (hi_incl && v <= hi) {
                    let b = min(u32(floor((v - lo) * inv_span)), 15u);
                    bins[b] += 1u;
                }
            }
        }
        var acc = less;
        var chosen = 15u;
        for (var b = 0u; b < 16u; b++) {
            acc += bins[b];
            if acc > mid_rank {
                chosen = b;
                break;
            }
        }
        let step = span / 16.0;
        let new_lo = lo + f32(chosen) * step;
        let new_hi = select(new_lo + step, hi, chosen == 15u);
        hi_incl = hi_incl && (chosen == 15u);
        lo = new_lo;
        hi = new_hi;
    }
    return 0.5 * (lo + hi);
}

// `effects::median` on linear RGBA (`u.a.x = r`). Uses 19-swap sorting network for r=1 and
// 4-pass 16-bin adaptive radix order-statistic selection for r >= 2.
@compute @workgroup_size(16, 16)
fn median_rgba(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let size = vec2<i32>(textureDimensions(src));
    let p = vec2<i32>(id.xy);
    let r = i32(u.a.x);
    if r == 1 {
        let p0 = vfx_load_clamped(p.x - 1, p.y - 1, size);
        let p1 = vfx_load_clamped(p.x,     p.y - 1, size);
        let p2 = vfx_load_clamped(p.x + 1, p.y - 1, size);
        let p3 = vfx_load_clamped(p.x - 1, p.y,     size);
        let p4 = vfx_load_clamped(p.x,     p.y,     size);
        let p5 = vfx_load_clamped(p.x + 1, p.y,     size);
        let p6 = vfx_load_clamped(p.x - 1, p.y + 1, size);
        let p7 = vfx_load_clamped(p.x,     p.y + 1, size);
        let p8 = vfx_load_clamped(p.x + 1, p.y + 1, size);
        let mr = vfx_median9(p0.r, p1.r, p2.r, p3.r, p4.r, p5.r, p6.r, p7.r, p8.r);
        let mg = vfx_median9(p0.g, p1.g, p2.g, p3.g, p4.g, p5.g, p6.g, p7.g, p8.g);
        let mb = vfx_median9(p0.b, p1.b, p2.b, p3.b, p4.b, p5.b, p6.b, p7.b, p8.b);
        let ma = vfx_median9(p0.a, p1.a, p2.a, p3.a, p4.a, p5.a, p6.a, p7.a, p8.a);
        textureStore(dst, p, vec4(mr, mg, mb, ma));
        return;
    }
    let mr = vfx_median_chan(p, size, r, 0);
    let mg = vfx_median_chan(p, size, r, 1);
    let mb = vfx_median_chan(p, size, r, 2);
    let ma = vfx_median_chan(p, size, r, 3);
    textureStore(dst, p, vec4(mr, mg, mb, ma));
}

fn vfx_quant512(v: f32) -> u32 {
    return min(u32(round(clamp(v, 0.0, 1.0) * 511.0)), 511u);
}

// Exact 512-level 2-pass radix median for `noise::dust_scratches` (`NB = 512`, 9-bit exact).
fn vfx_dust_median_chan(p: vec2<i32>, size: vec2<i32>, r: i32, ch: i32) -> f32 {
    let side = 2 * r + 1;
    let mid_rank = u32((side * side) / 2);
    var coarse = array<u32, 16>(
        0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
        0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
    );
    for (var dy = -r; dy <= r; dy++) {
        for (var dx = -r; dx <= r; dx++) {
            let q = vfx_quant512(vfx_load_clamped(p.x + dx, p.y + dy, size)[ch]);
            coarse[q >> 5u] += 1u;
        }
    }
    var acc = 0u;
    var top = 15u;
    for (var b = 0u; b < 16u; b++) {
        if acc + coarse[b] > mid_rank {
            top = b;
            break;
        }
        acc += coarse[b];
    }
    var even = array<u32, 16>(
        0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
        0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
    );
    var odd = array<u32, 16>(
        0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
        0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u,
    );
    for (var dy = -r; dy <= r; dy++) {
        for (var dx = -r; dx <= r; dx++) {
            let q = vfx_quant512(vfx_load_clamped(p.x + dx, p.y + dy, size)[ch]);
            if (q >> 5u) == top {
                let mid = (q >> 1u) & 15u;
                if (q & 1u) == 0u {
                    even[mid] += 1u;
                } else {
                    odd[mid] += 1u;
                }
            }
        }
    }
    for (var i = 0u; i < 16u; i++) {
        if acc + even[i] > mid_rank {
            return f32((top << 5u) | (i << 1u)) / 511.0;
        }
        acc += even[i];
        if acc + odd[i] > mid_rank {
            return f32((top << 5u) | (i << 1u) | 1u) / 511.0;
        }
        acc += odd[i];
    }
    return f32((top << 5u) | 31u) / 511.0;
}

// `noise::dust_scratches` on an already-encoded kept picture (`encode_kept -> dust_scratches -> decode_kept`).
// a.x: r, a.y: operateOnAlpha (0 or 1), p0.x: threshold / 255.0.
@compute @workgroup_size(16, 16)
fn dust_scratches(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let size = vec2<i32>(textureDimensions(src));
    let p = vec2<i32>(id.xy);
    let r = i32(u.a.x);
    let orig = textureLoad(src, p, 0);
    var m: vec4<f32>;
    if r == 1 {
        let q0 = round(clamp(vfx_load_clamped(p.x - 1, p.y - 1, size), vec4(0.0), vec4(1.0)) * 511.0);
        let q1 = round(clamp(vfx_load_clamped(p.x,     p.y - 1, size), vec4(0.0), vec4(1.0)) * 511.0);
        let q2 = round(clamp(vfx_load_clamped(p.x + 1, p.y - 1, size), vec4(0.0), vec4(1.0)) * 511.0);
        let q3 = round(clamp(vfx_load_clamped(p.x - 1, p.y,     size), vec4(0.0), vec4(1.0)) * 511.0);
        let q4 = round(clamp(vfx_load_clamped(p.x,     p.y,     size), vec4(0.0), vec4(1.0)) * 511.0);
        let q5 = round(clamp(vfx_load_clamped(p.x + 1, p.y,     size), vec4(0.0), vec4(1.0)) * 511.0);
        let q6 = round(clamp(vfx_load_clamped(p.x - 1, p.y + 1, size), vec4(0.0), vec4(1.0)) * 511.0);
        let q7 = round(clamp(vfx_load_clamped(p.x,     p.y + 1, size), vec4(0.0), vec4(1.0)) * 511.0);
        let q8 = round(clamp(vfx_load_clamped(p.x + 1, p.y + 1, size), vec4(0.0), vec4(1.0)) * 511.0);
        m = vec4(
            vfx_median9(q0.r, q1.r, q2.r, q3.r, q4.r, q5.r, q6.r, q7.r, q8.r),
            vfx_median9(q0.g, q1.g, q2.g, q3.g, q4.g, q5.g, q6.g, q7.g, q8.g),
            vfx_median9(q0.b, q1.b, q2.b, q3.b, q4.b, q5.b, q6.b, q7.b, q8.b),
            vfx_median9(q0.a, q1.a, q2.a, q3.a, q4.a, q5.a, q6.a, q7.a, q8.a),
        ) / 511.0;
    } else {
        m = vec4(
            vfx_dust_median_chan(p, size, r, 0),
            vfx_dust_median_chan(p, size, r, 1),
            vfx_dust_median_chan(p, size, r, 2),
            vfx_dust_median_chan(p, size, r, 3),
        );
    }
    var cand = orig;
    if u.a.y != 0u {
        let a = clamp(m.a, 0.0, 1.0);
        cand = vec4(min(m.r, a), min(m.g, a), min(m.b, a), a);
    } else if m.a > 1e-4 {
        let straight = min(m.rgb / m.a, vec3(1.0));
        cand = vec4(straight * orig.a, orig.a);
    }
    let d = abs(cand - orig);
    let diff = max(max(d.r, d.g), max(d.b, d.a));
    textureStore(dst, p, select(orig, cand, diff > u.p0.x));
}

// Extract unpremultiplied Rec.709 luminance plane for `color.shadowhighlight` local blur.
@compute @workgroup_size(16, 16)
fn sh_luma(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(src, p, 0);
    let c = select(vec3(0.0), px.rgb / px.a, px.a > 1e-6);
    textureStore(dst, p, vec4(luma(c), 0.0, 0.0, 1.0));
}

fn vfx_cubic_w(t_in: f32) -> f32 {
    let t = abs(t_in);
    if t < 1.0 {
        return 1.5 * t * t * t - 2.5 * t * t + 1.0;
    }
    if t < 2.0 {
        return -0.5 * t * t * t + 2.5 * t * t - 4.0 * t + 2.0;
    }
    return 0.0;
}

// `distort3::upscale` bicubic Catmull-Rom resampling into the cropped (padded) output window.
// a.x: w_up, a.y: h_up, a.z: pad, a.w: bilinear_alpha (0 or 1).
// p0: [kx, ky, off_x, off_y].
@compute @workgroup_size(16, 16)
fn upscale_bicubic(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let src_size = vec2<i32>(textureDimensions(src));
    let w_up = i32(u.a.x);
    let h_up = i32(u.a.y);
    let pad = i32(u.a.z);
    let off_x = i32(round(u.p0.z));
    let off_y = i32(round(u.p0.w));
    let gx = clamp(i32(id.x) - pad + off_x, 0, w_up - 1);
    let gy = clamp(i32(id.y) - pad + off_y, 0, h_up - 1);
    let sx = (f32(gx) + 0.5) / u.p0.x;
    let sy = (f32(gy) + 0.5) / u.p0.y;
    let fx = sx - 0.5;
    let fy = sy - 0.5;
    let x0 = i32(floor(fx));
    let y0 = i32(floor(fy));
    let tx = fx - f32(x0);
    let ty = fy - f32(y0);
    let wx = vec4(vfx_cubic_w(1.0 + tx), vfx_cubic_w(tx), vfx_cubic_w(1.0 - tx), vfx_cubic_w(2.0 - tx));
    let wy = vec4(vfx_cubic_w(1.0 + ty), vfx_cubic_w(ty), vfx_cubic_w(1.0 - ty), vfx_cubic_w(2.0 - ty));
    var o = vec4(0.0);
    for (var j = 0; j < 4; j++) {
        var row = vec4(0.0);
        for (var i = 0; i < 4; i++) {
            row += vfx_load_clamped(x0 - 1 + i, y0 - 1 + j, src_size) * wx[i];
        }
        o += row * wy[j];
    }
    let a = clamp(o.a, 0.0, 1.0);
    var res = vec4(
        clamp(o.r, 0.0, max(a, o.r)),
        clamp(o.g, 0.0, max(a, o.g)),
        clamp(o.b, 0.0, max(a, o.b)),
        a,
    );
    if u.a.w != 0u {
        let ba = bilinear_clamped(src, sx, sy).a;
        let k = select(0.0, ba / res.a, res.a > 1e-6);
        res = vec4(res.rgb * k, ba);
    }
    textureStore(dst, vec2<i32>(id.xy), res);
}

// `distort3::upscale` detail unsharp pass cropping the `pad` border (`src` = upscaled, `aux` = blurred).
// a.x: pad, p0.x: detail * 1.5.
@compute @workgroup_size(16, 16)
fn upscale_detail(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let pad = i32(u.a.x);
    let sp = vec2<i32>(id.xy) + vec2(pad, pad);
    let p = textureLoad(src, sp, 0);
    let q = textureLoad(aux, sp, 0);
    let k = u.p0.x;
    let a = p.a;
    let rgb = vec3(
        clamp(p.r + (p.r - q.r) * k, 0.0, max(a, p.r)),
        clamp(p.g + (p.g - q.g) * k, 0.0, max(a, p.g)),
        clamp(p.b + (p.b - q.b) * k, 0.0, max(a, p.b)),
    );
    textureStore(dst, vec2<i32>(id.xy), vec4(rgb, a));
}

// Strip-parallel O(1) horizontal wrap-around box blur per VR view (`immersive::blur_rows_wrap`).
// Dispatched as (ceil(w / strip), h, 1). a.x: layout (0=mono, 1=OU, 2=SBS), a.y: strip_len, p0.x: sigma.
@compute @workgroup_size(1, 64)
fn vr_box_wrap_h(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = vec2<i32>(textureDimensions(dst));
    let y = i32(id.y);
    if y >= size.y { return; }
    let strip = max(1, i32(u.a.y));
    let x_start = i32(id.x) * strip;
    if x_start >= size.x { return; }
    let x_end = min(x_start + strip, size.x);
    let vr_layout = u.a.x;

    // Determine vertical view bounds (vy, vh).
    var vh = size.y;
    var vy = y;
    if vr_layout == 1u && size.y >= 2 {
        let half_h = size.y / 2;
        if y < half_h {
            vh = half_h;
            vy = y;
        } else {
            vh = size.y - half_h;
            vy = y - half_h;
        }
    }

    // Iterate horizontal view slices overlapping [x_start, x_end).
    let half_w = size.x / 2;
    let sbs = vr_layout == 2u && size.x >= 2;
    let num_v = select(1, 2, sbs);
    for (var vi = 0; vi < num_v; vi++) {
        let vx0 = select(0, half_w, vi == 1);
        let vw = select(size.x, select(half_w, size.x - half_w, vi == 1), sbs);
        let seg_lo = max(x_start, vx0);
        let seg_hi = min(x_end, vx0 + vw);
        if seg_lo >= seg_hi {
            continue;
        }
        let lat = (0.5 - (f32(vy) + 0.5) / f32(vh)) * 3.14159265;
        let s = min(u.p0.x / max(cos(lat), 1e-3), f32(vw) * 0.25);
        var r = 0;
        if s > 0.3 {
            r = clamp(i32(round((sqrt(4.0 * s * s + 1.0) - 1.0) * 0.5)), 1, max(0, (vw - 1) / 2));
        }
        if r == 0 {
            for (var x = seg_lo; x < seg_hi; x++) {
                textureStore(dst, vec2(x, y), textureLoad(src, vec2(x, y), 0));
            }
            continue;
        }
        let inv = 1.0 / f32(2 * r + 1);
        var acc = vec4(0.0);
        let lx0 = seg_lo - vx0;
        for (var j = -r; j <= r; j++) {
            var idx = (lx0 + j) % vw;
            if idx < 0 { idx += vw; }
            acc += textureLoad(src, vec2(vx0 + idx, y), 0);
        }
        for (var x = seg_lo; x < seg_hi; x++) {
            textureStore(dst, vec2(x, y), acc * inv);
            let lx = x - vx0;
            var out_i = (lx - r) % vw;
            if out_i < 0 { out_i += vw; }
            var in_i = (lx + r + 1) % vw;
            if in_i < 0 { in_i += vw; }
            acc += textureLoad(src, vec2(vx0 + in_i, y), 0) - textureLoad(src, vec2(vx0 + out_i, y), 0);
        }
    }
}

// Strip-parallel O(1) vertical clamped box blur per VR view (`immersive::vr_blur_image` vertical axis).
// Dispatched as (w, ceil(h / strip), 1). a.x: radius r, a.y: layout (0=mono, 1=OU, 2=SBS), a.z: strip_len.
@compute @workgroup_size(64, 1)
fn vr_box_clamp_v(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = vec2<i32>(textureDimensions(dst));
    let x = i32(id.x);
    if x >= size.x { return; }
    let strip = max(1, i32(u.a.z));
    let y_start = i32(id.y) * strip;
    if y_start >= size.y { return; }
    let y_end = min(y_start + strip, size.y);
    let r = i32(u.a.x);
    let vr_layout = u.a.y;
    let ou = vr_layout == 1u && size.y >= 2;
    let half_h = size.y / 2;
    let num_v = select(1, 2, ou);
    let inv = 1.0 / f32(2 * r + 1);
    for (var vi = 0; vi < num_v; vi++) {
        let vy0 = select(0, half_h, vi == 1);
        let vh = select(size.y, select(half_h, size.y - half_h, vi == 1), ou);
        let vy_last = vy0 + vh - 1;
        let seg_lo = max(y_start, vy0);
        let seg_hi = min(y_end, vy0 + vh);
        if seg_lo >= seg_hi {
            continue;
        }
        var acc = vec4(0.0);
        for (var j = -r; j <= r; j++) {
            acc += textureLoad(src, vec2(x, clamp(seg_lo + j, vy0, vy_last)), 0);
        }
        for (var y = seg_lo; y < seg_hi; y++) {
            textureStore(dst, vec2(x, y), acc * inv);
            let out_y = clamp(y - r, vy0, vy_last);
            let in_y = clamp(y + r + 1, vy0, vy_last);
            acc += textureLoad(src, vec2(x, in_y), 0) - textureLoad(src, vec2(x, out_y), 0);
        }
    }
}

// `immersive::apply` post-combine for `vr_sharpen` (a.x == 1) and `vr_denoise` (a.x == 2).
// src = original, aux = vr_blurred. a.y: show_noise (for denoise). p0.x: amt or thr.
@compute @workgroup_size(16, 16)
fn vr_finish(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p_xy = vec2<i32>(id.xy);
    let p = textureLoad(src, p_xy, 0);
    let q = textureLoad(aux, p_xy, 0);
    if u.a.x == 1u {
        let rgb = max(p.rgb + (p.rgb - q.rgb) * u.p0.x, vec3(0.0));
        textureStore(dst, p_xy, vec4(rgb, p.a));
    } else {
        let diff = abs(p.rgb - q.rgb);
        let d = max(max(diff.r, diff.g), diff.b);
        let thr = u.p0.x;
        let k = exp(-(d * d) / (thr * thr));
        let o = p + (q - p) * k;
        if u.a.y != 0u {
            let vis = max((p.rgb - o.rgb) * 4.0 + vec3(0.18), vec3(0.0)) * p.a;
            textureStore(dst, p_xy, vec4(vis, p.a));
        } else {
            textureStore(dst, p_xy, o);
        }
    }
}

fn load_aux_or_clear(p: vec2<i32>) -> vec4<f32> {
    let size = vec2<i32>(textureDimensions(aux));
    if p.x < 0 || p.y < 0 || p.x >= size.x || p.y >= size.y {
        return vec4(0.0);
    }
    return textureLoad(aux, p, 0);
}

fn sample_aux(x: f32, y: f32) -> vec4<f32> {
    let f = vec2(x, y) - 0.5;
    let p0 = floor(f);
    let t = f - p0;
    let p = vec2<i32>(p0);
    let a = load_aux_or_clear(p);
    let b = load_aux_or_clear(p + vec2(1, 0));
    let c = load_aux_or_clear(p + vec2(0, 1));
    let d = load_aux_or_clear(p + vec2(1, 1));
    let top = a + (b - a) * t.x;
    let bottom = c + (d - c) * t.x;
    return top + (bottom - top) * t.y;
}

// `color::apply_matte` (`key.trackmatte`): multiplies `src` (layer) by `aux` (output-sized
// matte track) sampled through affine `to_output` (`x' = a*x + c*y + e`, `y' = b*x + d*y + f`).
// a.x: use_luma (0=alpha, 1=luma), a.y: reverse (0 or 1).
// p0: [a, b, c, d], p1.xy: [e, f].
@compute @workgroup_size(16, 16)
fn track_matte(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let px = textureLoad(src, p, 0);
    let lx = f32(id.x) + 0.5;
    let ly = f32(id.y) + 0.5;
    let ox = u.p0.x * lx + u.p0.z * ly + u.p1.x;
    let oy = u.p0.y * lx + u.p0.w * ly + u.p1.y;
    let s = sample_aux(ox, oy);
    var v = s.a;
    if u.a.x != 0u {
        let lv = clamp(luma(s.rgb), 0.0, 1.0);
        v = select(1.055 * pow(lv, 1.0 / 2.4) - 0.055, lv * 12.92, lv <= 0.0031308);
    }
    if u.a.y != 0u {
        v = 1.0 - v;
    }
    textureStore(dst, p, px * clamp(v, 0.0, 1.0));
}

// Projective `3x3` homography UV pullback with Riemannian pullback metric tensor (`G = J^T J`)
// anisotropic Heckbert EWA filtering (reduces identically to bilinear at unit/magnifying scale).
// p0: [h00, h01, h02, h10], p1: [h11, h12, h20, h21], p2: [h22, opacity, repeat_edge, 0].
@compute @workgroup_size(16, 16)
fn ewa_homography(@builtin(global_invocation_id) id: vec3<u32>) {
    if !inside(id) { return; }
    let p = vec2<i32>(id.xy);
    let s = vec2<i32>(textureDimensions(src));
    let pc = vec2<f32>(id.xy) + 0.5;
    let hw = u.p1.z * pc.x + u.p1.w * pc.y + u.p2.x;
    if abs(hw) <= 1e-6 {
        textureStore(dst, p, vec4<f32>(0.0));
        return;
    }
    let inv_w = 1.0 / hw;
    let uu = (u.p0.x * pc.x + u.p0.y * pc.y + u.p0.z) * inv_w;
    let vv = (u.p0.w * pc.x + u.p1.x * pc.y + u.p1.y) * inv_w;
    let repeat_edge = u.p2.z != 0.0;
    if !repeat_edge && (uu < -1.0 || vv < -1.0 || uu > f32(s.x) + 1.0 || vv > f32(s.y) + 1.0) {
        textureStore(dst, p, vec4<f32>(0.0));
        return;
    }
    let ux = (u.p0.x - uu * u.p1.z) * inv_w;
    let uy = (u.p0.y - uu * u.p1.w) * inv_w;
    let vx = (u.p0.w - vv * u.p1.z) * inv_w;
    let vy = (u.p1.x - vv * u.p1.w) * inv_w;
    let ga = ux * ux + vx * vx;
    let gb = ux * uy + vx * vy;
    let gc = uy * uy + vy * vy;
    let half_tr = 0.5 * (ga + gc);
    let diff = 0.5 * (ga - gc);
    let disc = sqrt(diff * diff + gb * gb);
    let lambda_max = max(half_tr + disc, 0.0);
    let lambda_min = max(half_tr - disc, 0.0);
    var color: vec4<f32>;
    if lambda_max <= 1.0001 {
        color = select(sample(uu, vv), bilinear_clamped(src, uu, vv), repeat_edge);
    } else {
        var vmax = vec2<f32>(1.0, 0.0);
        if abs(gb) > 1e-10 * max(ga + gc, 1.0) {
            let e1 = vec2<f32>(lambda_max - gc, gb);
            let e2 = vec2<f32>(gb, lambda_max - ga);
            let chosen = select(e2, e1, dot(e1, e1) >= dot(e2, e2));
            vmax = chosen * (1.0 / sqrt(max(dot(chosen, chosen), 1e-20)));
        } else if gc > ga {
            vmax = vec2<f32>(0.0, 1.0);
        }
        let vmin = vec2<f32>(-vmax.y, vmax.x);
        let major_uv = vec2<f32>(ux * vmax.x + uy * vmax.y, vx * vmax.x + vy * vmax.y);
        let minor_uv = vec2<f32>(ux * vmin.x + uy * vmin.y, vx * vmin.x + vy * vmin.y);
        let n_maj = i32(clamp(ceil(sqrt(lambda_max)), 1.0, 8.0));
        let n_min = i32(clamp(ceil(sqrt(lambda_min)), 1.0, 4.0));
        var acc = vec4<f32>(0.0);
        var wsum = 0.0;
        for (var j = 0; j < n_min; j++) {
            var tj = 0.0;
            if n_min > 1 {
                tj = (f32(j) + 0.5) / f32(n_min) - 0.5;
            }
            for (var i = 0; i < n_maj; i++) {
                var ti = 0.0;
                if n_maj > 1 {
                    ti = (f32(i) + 0.5) / f32(n_maj) - 0.5;
                }
                let wt = exp(-2.0 * (ti * ti + tj * tj));
                let sx = uu + major_uv.x * ti + minor_uv.x * tj;
                let sy = vv + major_uv.y * ti + minor_uv.y * tj;
                let tap = select(sample(sx, sy), bilinear_clamped(src, sx, sy), repeat_edge);
                acc += tap * wt;
                wsum += wt;
            }
        }
        color = acc * (1.0 / max(wsum, 1e-8));
    }
    textureStore(dst, p, color * u.p2.y);
}

// Warp Stabilizer Synthesize Edges border fill: composites the already-warped `aux` picture over
// clamped bilinear samples from the unwarped `src` picture at `inv * (p + 0.5)` wherever
// `aux.a < 0.999` (exact match to CPU `temporal::warp_stabilizer` framing == 3).
// p0 = (inv.a, inv.b, inv.c, inv.d), p1 = (inv.e, inv.f, 0, 0).
@compute @workgroup_size(16, 16)
fn warp_synthesize_edges(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(dst);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let p = vec2<i32>(id.xy);
    let warped = textureLoad(aux, p, 0);
    if warped.a >= 0.999 {
        textureStore(dst, p, warped);
        return;
    }
    let x = f32(p.x) + 0.5;
    let y = f32(p.y) + 0.5;
    let sx = u.p0.x * x + u.p0.z * y + u.p1.x;
    let sy = u.p0.y * x + u.p0.w * y + u.p1.y;
    let fill = bilinear_clamped(src, sx, sy);
    let k = 1.0 - warped.a;
    textureStore(dst, p, warped + fill * k);
}
