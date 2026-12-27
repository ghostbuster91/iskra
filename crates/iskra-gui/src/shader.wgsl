// Unified instanced quad shader for iskra Slice 0:
// kind = 0: solid rectangle (backgrounds, cursor, underlines, strikethrough, backdrop)
// kind = 1: monochrome alpha glyph from atlas (tinted by instance.color)
// kind = 2: RGBA color glyph from atlas (emoji)
// kind = 3: rounded rectangle card with crisp border (native floating UI chrome)
// kind = 4: wavy undercurl
// kind = 5: Kitty graphics image (RGBA texture bound in place of the atlas, normalized uv)

struct Uniforms {
    viewport: vec2<f32>,
    atlas_size: vec2<f32>,
    // Scene-space origin on the surface (shifted down below the client-side title bar).
    origin: vec2<f32>,
    _pad: vec2<f32>,
    // Of the theme, around the cards.
    card_border: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u: Uniforms;

@group(0) @binding(1)
var atlas_tex: texture_2d<f32>;

@group(0) @binding(2)
var atlas_sampler: sampler;

struct InstanceInput {
    @location(0) rect: vec4<f32>,      // x, y, w, h in pixels
    @location(1) uv: vec4<f32>,        // u0, v0, u1, v1 in atlas pixels (normalized for kind 5)
    @location(2) color: vec4<f32>,     // rgba
    @location(3) kind: u32,
};

struct VertexOutput {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) local_px: vec2<f32>,
    @location(2) size_px: vec2<f32>,
    @location(3) color: vec4<f32>,
    @location(4) @interpolate(flat) kind: u32,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: InstanceInput) -> VertexOutput {
    // 4-vertex TriangleStrip per instance: (0,0), (1,0), (0,1), (1,1).
    let c = vec2<f32>(f32(vid & 1u), f32(vid >> 1u));
    let px = inst.rect.xy + c * inst.rect.zw + u.origin;
    let ndc = vec2<f32>(
        (px.x / u.viewport.x) * 2.0 - 1.0,
        1.0 - (px.y / u.viewport.y) * 2.0,
    );

    var out: VertexOutput;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    let uv = mix(inst.uv.xy, inst.uv.zw, c);
    out.uv = select(uv / u.atlas_size, uv, inst.kind == 5u);
    out.local_px = c * inst.rect.zw;
    out.size_px = inst.rect.zw;
    out.color = inst.color;
    out.kind = inst.kind;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    if in.kind == 0u {
        return in.color;
    }
    if in.kind == 1u {
        let a = textureSampleLevel(atlas_tex, atlas_sampler, in.uv, 0.0).a;
        return vec4<f32>(in.color.rgb, in.color.a * a);
    }
    if in.kind == 2u {
        let tex = textureSampleLevel(atlas_tex, atlas_sampler, in.uv, 0.0);
        return vec4<f32>(tex.rgb, tex.a * in.color.a);
    }
    if in.kind == 5u {
        let tex = textureSampleLevel(atlas_tex, atlas_sampler, in.uv, 0.0);
        return vec4<f32>(tex.rgb, tex.a * in.color.a);
    }
    if in.kind == 3u {
        // Rounded card SDF with a crisp 1.5px border.
        let half = in.size_px * 0.5;
        let radius = min(10.0, min(half.x, half.y));
        let p = abs(in.local_px - half) - (half - vec2<f32>(radius));
        let dist = length(max(p, vec2<f32>(0.0))) + min(max(p.x, p.y), 0.0) - radius;
        let alpha = 1.0 - smoothstep(-0.75, 0.75, dist);
        if alpha <= 0.001 {
            discard;
        }
        let border = smoothstep(-2.0, -0.75, dist);
        let rgb = mix(in.color.rgb, u.card_border.rgb, border * 0.85);
        return vec4<f32>(rgb, in.color.a * alpha);
    }
    // kind == 4u: curly undercurl, three lines high. Whole waves fit in the cell, so the wave goes
    // on in the next one.
    let line = in.size_px.y / 3.0;
    let waves = max(round(in.size_px.x / (7.4 * line)), 1.0);
    let phase = in.local_px.x / in.size_px.x * waves * 6.2831853;
    let wave_y = (sin(phase) * 0.5 + 0.5) * (in.size_px.y - line) + 0.5 * line;
    let d = abs(in.local_px.y - wave_y);
    let a = 1.0 - smoothstep(0.8 * line - 0.4, 0.8 * line + 0.4, d);
    return vec4<f32>(in.color.rgb, in.color.a * a);
}
