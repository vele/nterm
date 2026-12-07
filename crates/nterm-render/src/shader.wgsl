// One quad per instance: cell backgrounds, glyphs, cursor and UI shapes, in one draw call.
//
// `mode` picks what the quad is:
//   0      glyph mask or plain rectangle (rectangles sample a solid white atlas patch)
//   1      color glyph (emoji), premultiplied
//   >= 2   rounded rectangle, corner radius = mode - 2 (uv carries local pixel coords)
//   <= -1  "×" cross filling the quad, stroke width = -mode - 1

struct Globals {
    screen: vec2<f32>,
    atlas: vec2<f32>,
};

@group(0) @binding(0) var<uniform> g: Globals;
@group(0) @binding(1) var atlas_tex: texture_2d<f32>;
@group(0) @binding(2) var atlas_smp: sampler;

struct Instance {
    @location(0) pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) uv: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) mode: f32,
};

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) mode: f32,
    @location(3) @interpolate(flat) size: vec2<f32>,
    @location(4) local: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32, inst: Instance) -> VOut {
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let px = inst.pos + corner * inst.size;
    var out: VOut;
    out.pos = vec4<f32>(px.x / g.screen.x * 2.0 - 1.0, 1.0 - px.y / g.screen.y * 2.0, 0.0, 1.0);
    out.uv = (inst.uv.xy + corner * inst.uv.zw) / g.atlas;
    out.color = inst.color;
    out.mode = inst.mode;
    out.size = inst.size;
    out.local = corner * inst.size;
    return out;
}

fn coverage(d: f32) -> f32 {
    return clamp(0.5 - d, 0.0, 1.0);
}

@fragment
fn fs(in: VOut) -> @location(0) vec4<f32> {
    // Sample first: texture sampling must happen in uniform control flow.
    let t = textureSample(atlas_tex, atlas_smp, in.uv);
    if (in.mode >= 9999.5) {
        // Soft glow: a rounded rect whose edge fades out over `soft` pixels.
        let soft = max(in.mode - 10000.0, 1.0);
        let half = in.size * 0.5;
        let q = abs(in.local - half) - half + vec2<f32>(soft * 2.0);
        let d = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - soft;
        let x = clamp(1.0 - (d + soft) / (2.0 * soft), 0.0, 1.0);
        let a = x * x * (3.0 - 2.0 * x) * in.color.a;
        return vec4<f32>(in.color.rgb * a, a);
    }
    if (in.mode >= 1.5) {
        let r = min(in.mode - 2.0, min(in.size.x, in.size.y) * 0.5);
        let half = in.size * 0.5;
        let q = abs(in.local - half) - half + vec2<f32>(r);
        let d = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
        let a = coverage(d) * in.color.a;
        return vec4<f32>(in.color.rgb * a, a);
    }
    if (in.mode <= -0.5) {
        let stroke = -in.mode - 1.0;
        let p = in.local - in.size * 0.5;
        let d = min(abs(p.x - p.y), abs(p.x + p.y)) * 0.70710678 - stroke * 0.5;
        let a = coverage(d) * in.color.a;
        return vec4<f32>(in.color.rgb * a, a);
    }
    if (in.mode > 0.5) {
        return t * in.color.a;
    }
    // Text: blending in sRGB space thins light-on-dark glyphs, so lift their coverage
    // the way DirectWrite and Chromium do (gamma ~1.8 for white, none for black text).
    let lum = dot(in.color.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    let cov = pow(t.a, mix(1.0, 0.6, lum));
    let a = cov * in.color.a;
    return vec4<f32>(in.color.rgb * a, a);
}
