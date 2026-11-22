// 圆角矩形：每个实例一个矩形，用有向距离场做抗锯齿，并按裁剪矩形丢弃像素。

struct Viewport {
    size: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0) var<uniform> viewport: Viewport;

struct Instance {
    @location(0) rect: vec4<f32>,   // x, y, w, h（物理像素）
    @location(1) color: vec4<f32>,
    @location(2) clip: vec4<f32>,   // x0, y0, x1, y1
    @location(3) radius: f32,
};

struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) pixel: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) rect: vec4<f32>,
    @location(3) clip: vec4<f32>,
    @location(4) radius: f32,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32, inst: Instance) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
    );
    let p = inst.rect.xy + corners[index] * inst.rect.zw;
    var out: VsOut;
    out.position = vec4<f32>(
        p.x / viewport.size.x * 2.0 - 1.0,
        1.0 - p.y / viewport.size.y * 2.0,
        0.0,
        1.0,
    );
    out.pixel = p;
    out.color = inst.color;
    out.rect = inst.rect;
    out.clip = inst.clip;
    out.radius = inst.radius;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    if (in.pixel.x < in.clip.x || in.pixel.y < in.clip.y || in.pixel.x > in.clip.z || in.pixel.y > in.clip.w) {
        discard;
    }
    let half = in.rect.zw * 0.5;
    let center = in.rect.xy + half;
    let r = min(in.radius, min(half.x, half.y));
    let q = abs(in.pixel - center) - (half - vec2<f32>(r, r));
    let d = length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
    let alpha = clamp(0.5 - d, 0.0, 1.0);
    return vec4<f32>(in.color.rgb, in.color.a * alpha);
}
