// NV12 (BT.709, limited range) video tile.
//
// Iced sets the render pass viewport to the widget bounds, so clip space [-1, 1] covers the
// tile. `params.scale` shrinks the quad to letterbox the frame at its own aspect ratio, and the
// fragment shaders round its corners, writing premultiplied alpha. Frames larger than the quad are
// shrunk with an area filter (`sample_area`), which keeps small text sharper than mipmaps would.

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

// The most texels `sample_area` averages along one axis. Frames shrunk further (tiles a few pixels
// wide) skip some, so that no pixel ever costs an unbounded number of samples.
const MAX_FOOTPRINT: f32 = 64.0;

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

// `tex` averaged over the area that the output pixel at `uv` covers, each texel weighted by how
// much of it lies inside. A plain bilinear sample reads only 2x2 texels, so a shrunk frame would
// lose thin lines and letter strokes. At 1:1 or enlarged, this is that one bilinear sample.
fn sample_area(tex: texture_2d<f32>, uv: vec2<f32>) -> vec4<f32> {
    let dims = vec2<f32>(textureDimensions(tex));
    let footprint = clamp(dims / params.size, vec2<f32>(1.0), vec2<f32>(MAX_FOOTPRINT));
    let lo = uv * dims - footprint * 0.5;
    let hi = lo + footprint;
    let first = floor(lo);
    let blocks = vec2<i32>(ceil((hi - first) * 0.5));

    var sum = vec4<f32>(0.0);
    for (var j = 0; j < blocks.y; j++) {
        for (var i = 0; i < blocks.x; i++) {
            // Covered width and height of the near and far texels of this 2x2 block.
            let texel = first + 2.0 * vec2<f32>(f32(i), f32(j));
            let near = max(min(texel + 1.0, hi) - max(texel, lo), vec2<f32>(0.0));
            let far = max(min(texel + 2.0, hi) - max(texel + 1.0, lo), vec2<f32>(0.0));
            let weight = near + far;
            // One bilinear sample, placed so that the GPU blends the four texels by those weights.
            let at = texel + 0.5 + far / max(weight, vec2<f32>(1e-6));
            sum += textureSampleLevel(tex, samp, at / dims, 0.0) * weight.x * weight.y;
        }
    }
    return sum / (footprint.x * footprint.y);
}

// BT.709 limited range (Y 16..235, Cb/Cr 16..240) to gamma-encoded RGB.
fn nv12_to_rgb(uv: vec2<f32>) -> vec3<f32> {
    let y = (sample_area(y_tex, uv).r - 16.0 / 255.0) * (255.0 / 219.0);
    let c = (sample_area(uv_tex, uv).rg - vec2<f32>(128.0 / 255.0)) * (255.0 / 224.0);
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
