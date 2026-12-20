// 视频与图标贴图：
// rect=(x,y,w,h)，viewport=(宽,高,opaque_flag,sharpness)，
// color_adj=(brightness,contrast,saturation,color_temp)，
// xform=(rot_steps,zoom,pan_x,pan_y)，fx=(curvature,fill,uv_scale_x,uv_scale_y)。
// 坐标为物理像素。
struct Params {
    rect: vec4<f32>,
    viewport: vec4<f32>,
    color_adj: vec4<f32>,
    xform: vec4<f32>,
    fx: vec4<f32>,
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

fn rotate_uv(uv: vec2<f32>, rot_steps: f32) -> vec2<f32> {
    if rot_steps > 2.5 {
        return vec2<f32>(1.0 - uv.y, uv.x);
    }
    if rot_steps > 1.5 {
        return vec2<f32>(1.0 - uv.x, 1.0 - uv.y);
    }
    if rot_steps > 0.5 {
        return vec2<f32>(uv.y, 1.0 - uv.x);
    }
    return uv;
}

@fragment
fn fs_main(v: VOut) -> @location(0) vec4<f32> {
    if p.viewport.z <= 0.5 {
        return textureSampleLevel(tex, samp, v.uv, 0.0);
    }

    var uv = v.uv;
    let curv = clamp(p.fx.x, 0.0, 1.0);
    if curv > 0.001 {
        let c = uv - vec2<f32>(0.5, 0.5);
        let r2 = dot(c, c);
        uv = vec2<f32>(0.5, 0.5) + c * (1.0 + curv * 0.12 * r2);
        if uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0 {
            return vec4<f32>(0.02, 0.025, 0.035, 1.0);
        }
    }

    // 铺满裁切比例缩放（默认 (1, 1) 无裁切）。
    let uv_scale = max(p.fx.zw, vec2<f32>(0.1, 0.1));
    uv = (uv - vec2<f32>(0.5, 0.5)) * uv_scale + vec2<f32>(0.5, 0.5);

    // 局部放大与平移。
    let zoom = max(p.xform.y, 1.0);
    let half_span = 0.5 / zoom;
    let max_pan = max(0.5 - half_span, 0.0);
    let pan = clamp(p.xform.zw, vec2<f32>(-max_pan), vec2<f32>(max_pan));
    uv = (uv - vec2<f32>(0.5, 0.5)) / zoom + vec2<f32>(0.5, 0.5) + pan;

    // 90° 步进顺时针旋转。
    let rot_steps = p.xform.x;
    uv = clamp(rotate_uv(uv, rot_steps), vec2<f32>(0.0), vec2<f32>(1.0));

    let base = textureSampleLevel(tex, samp, uv, 0.0);
    let raw_tex_size = vec2<f32>(textureDimensions(tex));
    let swapped = (rot_steps > 0.5 && rot_steps < 1.5) || (rot_steps > 2.5);
    let orient_tex = select(raw_tex_size, vec2<f32>(raw_tex_size.y, raw_tex_size.x), swapped);
    let dst_size = max(p.rect.zw, vec2<f32>(1.0));
    let ratio = (orient_tex * uv_scale / zoom) / dst_size;
    let sharp_amt = clamp(p.viewport.w, 0.0, 1.0);

    var rgb = base.rgb;

    // 缩小显示（例如 2K / Retina 画面缩进窗口或 1080p 屏幕）：
    // 按目标像素覆盖的源纹理区域做 4 点超采样，消除单点双线性缩小导致的细文字锯齿与闪烁。
    if ratio.x > 1.04 || ratio.y > 1.04 {
        let d = (vec2<f32>(0.25) / dst_size) * uv_scale / zoom;
        let off = select(d, vec2<f32>(d.y, d.x), swapped);
        let c0 = textureSampleLevel(tex, samp, clamp(uv + vec2<f32>(-off.x, -off.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).rgb;
        let c1 = textureSampleLevel(tex, samp, clamp(uv + vec2<f32>( off.x, -off.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).rgb;
        let c2 = textureSampleLevel(tex, samp, clamp(uv + vec2<f32>(-off.x,  off.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).rgb;
        let c3 = textureSampleLevel(tex, samp, clamp(uv + vec2<f32>( off.x,  off.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).rgb;
        let avg = (c0 + c1 + c2 + c3) * 0.25;
        let mn = min(min(c0, c1), min(c2, c3));
        let mx = max(max(c0, c1), max(c2, c3));
        rgb = clamp(avg + (base.rgb - avg) * (0.15 + sharp_amt * 0.45), mn, mx);
    } else if sharp_amt > 0.01 && (ratio.x < 0.96 || ratio.y < 0.96 || sharp_amt > 0.45) {
        // 放大显示或开启代码锐化：局部最小/最大包络钳位的对比度自适应锐化，提升文字清晰度且零白边振铃。
        let step = vec2<f32>(1.0) / max(raw_tex_size, vec2<f32>(1.0));
        let n = textureSampleLevel(tex, samp, clamp(uv + vec2<f32>(0.0, -step.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).rgb;
        let s = textureSampleLevel(tex, samp, clamp(uv + vec2<f32>(0.0,  step.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).rgb;
        let w = textureSampleLevel(tex, samp, clamp(uv + vec2<f32>(-step.x, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).rgb;
        let e = textureSampleLevel(tex, samp, clamp(uv + vec2<f32>( step.x, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).rgb;
        let mn = min(base.rgb, min(min(n, s), min(w, e)));
        let mx = max(base.rgb, max(max(n, s), max(w, e)));
        let blur = (n + s + w + e) * 0.25;
        let contrast_env = max(mx - mn, vec3<f32>(0.0));
        let adapt = clamp(contrast_env * 3.0, vec3<f32>(0.0), vec3<f32>(1.0));
        rgb = clamp(base.rgb + (base.rgb - blur) * (sharp_amt * adapt), mn, mx);
    }

    // 实时 GPU 色彩调校：亮度、对比度、饱和度、色温（暖色护眼滤蓝光 / 冷白清晰）。
    let brightness = p.color_adj.x;
    let contrast = p.color_adj.y;
    let saturation = p.color_adj.z;
    let color_temp = p.color_adj.w;

    rgb = (rgb - vec3<f32>(0.5)) * contrast + vec3<f32>(0.5 + brightness);
    let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    rgb = mix(vec3<f32>(luma), rgb, saturation);

    if abs(color_temp) > 0.001 {
        let warm = max(-color_temp, 0.0);
        let cool = max(color_temp, 0.0);
        rgb = vec3<f32>(
            rgb.r * (1.0 + warm * 0.08 - cool * 0.05),
            rgb.g * (1.0 - warm * 0.03),
            rgb.b * (1.0 - warm * 0.28 + cool * 0.10),
        );
    }

    // 环幕影院柔和边角暗角。
    if curv > 0.001 {
        let vc = v.uv - vec2<f32>(0.5, 0.5);
        let vig = 1.0 - curv * 0.24 * dot(vc, vc) * 2.0;
        rgb = rgb * clamp(vig, 0.72, 1.0);
    }

    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
