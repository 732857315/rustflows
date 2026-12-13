// 视频与图标贴图：rect=(x,y,w,h)，viewport=(宽,高,opaque_flag,0)。坐标为物理像素。
struct Params {
    rect: vec4<f32>,
    viewport: vec4<f32>,
};

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
    );
    let c = corners[i];
    let px = p.rect.xy + c * p.rect.zw;
    var o: VOut;
    o.pos = vec4<f32>(px.x / p.viewport.x * 2.0 - 1.0, 1.0 - px.y / p.viewport.y * 2.0, 0.0, 1.0);
    o.uv = c;
    return o;
}

@fragment
fn fs_main(v: VOut) -> @location(0) vec4<f32> {
    let base = textureSampleLevel(tex, samp, v.uv, 0.0);
    if p.viewport.z <= 0.5 {
        return base;
    }
    let tex_size = vec2<f32>(textureDimensions(tex));
    let dst_size = max(p.rect.zw, vec2<f32>(1.0));
    let ratio = tex_size / dst_size;

    // 缩小显示（例如 2K / Retina 画面缩进窗口或 1080p 屏幕）：
    // 按目标像素覆盖的源纹理区域做 4 点超采样，消除单点双线性缩小导致的细文字锯齿与闪烁。
    if ratio.x > 1.04 || ratio.y > 1.04 {
        let d = vec2<f32>(0.25) / dst_size;
        let c0 = textureSampleLevel(tex, samp, v.uv + vec2<f32>(-d.x, -d.y), 0.0).rgb;
        let c1 = textureSampleLevel(tex, samp, v.uv + vec2<f32>( d.x, -d.y), 0.0).rgb;
        let c2 = textureSampleLevel(tex, samp, v.uv + vec2<f32>(-d.x,  d.y), 0.0).rgb;
        let c3 = textureSampleLevel(tex, samp, v.uv + vec2<f32>( d.x,  d.y), 0.0).rgb;
        let avg = (c0 + c1 + c2 + c3) * 0.25;
        let mn = min(min(c0, c1), min(c2, c3));
        let mx = max(max(c0, c1), max(c2, c3));
        let crisp = clamp(avg + (base.rgb - avg) * 0.25, mn, mx);
        return vec4<f32>(crisp, 1.0);
    }

    // 放大显示（例如 1080p 画面全屏到 2K / 4K / Retina 屏）：
    // 局部最小/最大包络钳位的对比度自适应锐化，提升代码与 UI 文字清晰度且零白边振铃。
    if ratio.x < 0.96 || ratio.y < 0.96 {
        let step = vec2<f32>(1.0) / max(tex_size, vec2<f32>(1.0));
        let n = textureSampleLevel(tex, samp, v.uv + vec2<f32>(0.0, -step.y), 0.0).rgb;
        let s = textureSampleLevel(tex, samp, v.uv + vec2<f32>(0.0,  step.y), 0.0).rgb;
        let w = textureSampleLevel(tex, samp, v.uv + vec2<f32>(-step.x, 0.0), 0.0).rgb;
        let e = textureSampleLevel(tex, samp, v.uv + vec2<f32>( step.x, 0.0), 0.0).rgb;
        let mn = min(base.rgb, min(min(n, s), min(w, e)));
        let mx = max(base.rgb, max(max(n, s), max(w, e)));
        let blur = (n + s + w + e) * 0.25;
        let contrast = max(mx - mn, vec3<f32>(0.0));
        let adapt = clamp(contrast * 3.0, vec3<f32>(0.0), vec3<f32>(1.0));
        let sharp = clamp(base.rgb + (base.rgb - blur) * (0.42 * adapt), mn, mx);
        return vec4<f32>(sharp, 1.0);
    }

    // 1:1 原始像素匹配：原样输出，零干预。
    return vec4<f32>(base.rgb, 1.0);
}
