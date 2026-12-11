// NV12 (BT.709, limited range) video tile.
//
// Iced sets the render pass viewport to the widget bounds, so clip space [-1, 1] covers the
// tile. `params.scale` shrinks the quad to letterbox the frame at its own aspect ratio, and the
// fragment shaders round its corners, writing premultiplied alpha.

struct Params {
    // Clip-space half-extents of the frame quad.
    scale: vec2<f32>,
    // The quad's size in physical pixels.
    size: vec2<f32>,
    // x: corner radius in physical pixels (0 = square corners); yzw unused.
    corner: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var y_tex: texture_2d<f32>;
@group(0) @binding(2) var uv_tex: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;

struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// Four-vertex triangle strip: top-left, top-right, bottom-left, bottom-right.
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VsOut {
    let x = f32(index & 1u);
    let y = f32((index >> 1u) & 1u);
    var out: VsOut;
    out.position = vec4<f32>(
        (x * 2.0 - 1.0) * params.scale.x,
        (1.0 - y * 2.0) * params.scale.y,
        0.0,
        1.0,
    );
    out.uv = vec2<f32>(x, y);
    return out;
}

// BT.709 limited range (Y 16..235, Cb/Cr 16..240) to gamma-encoded RGB.
fn nv12_to_rgb(uv: vec2<f32>) -> vec3<f32> {
    let y = (textureSample(y_tex, samp, uv).r - 16.0 / 255.0) * (255.0 / 219.0);
    let c = (textureSample(uv_tex, samp, uv).rg - vec2<f32>(128.0 / 255.0)) * (255.0 / 224.0);
    let rgb = vec3<f32>(
        y + 1.5748 * c.y,
        y - 0.1873 * c.x - 0.4681 * c.y,
        y + 1.8556 * c.x,
    );
    return clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

// Inverse sRGB transfer function, for sRGB render targets that re-encode on write.
fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

// How much of the pixel at `uv` lies inside the quad's rounded corners, antialiased over about
// one pixel (a rounded-box signed distance).
fn coverage(uv: vec2<f32>) -> f32 {
    let radius = params.corner.x;
    let q = abs((uv - vec2<f32>(0.5)) * params.size) - params.size * 0.5 + vec2<f32>(radius);
    let dist = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - radius;
    return clamp(0.5 - dist, 0.0, 1.0);
}

// For non-sRGB targets (Iced's default with `web-colors`): write gamma-encoded values as-is.
@fragment
fn fs_gamma(in: VsOut) -> @location(0) vec4<f32> {
    let alpha = coverage(in.uv);
    return vec4<f32>(nv12_to_rgb(in.uv) * alpha, alpha);
}

// For sRGB targets: write linear values so the hardware encode restores the original signal.
@fragment
fn fs_srgb_target(in: VsOut) -> @location(0) vec4<f32> {
    let alpha = coverage(in.uv);
    return vec4<f32>(srgb_to_linear(nv12_to_rgb(in.uv)) * alpha, alpha);
}
