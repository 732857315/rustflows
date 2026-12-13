//! 与 X11 系统调用无关的换算：鼠标按钮映射、滚轮步数、坐标归一化与画面缩放。

use rf_platform_api::{DisplayDesc, ScreenFrame};

/// RustFlows 按钮编号（1 左、2 右、3 中、4 后退、5 前进）→ X11 按钮号。
pub fn button_to_x11(button: u8) -> Option<u32> {
    match button {
        1 => Some(1), // 左键
        2 => Some(3), // 右键
        3 => Some(2), // 中键
        4 => Some(8), // 后退
        5 => Some(9), // 前进
        _ => None,
    }
}

/// X11 按钮号 → RustFlows 按钮编号。
pub fn button_from_x11(button: u32) -> Option<u8> {
    match button {
        1 => Some(1),
        3 => Some(2),
        2 => Some(3),
        8 => Some(4),
        9 => Some(5),
        _ => None,
    }
}

/// 滚轮像素位移转为 X11 滚动按钮（4 上、5 下、6 左、7 右）及点击次数（最多 16 次）。
pub fn wheel_clicks(delta: i32, positive_btn: u32, negative_btn: u32) -> Option<(u32, u32)> {
    if delta == 0 {
        return None;
    }
    let btn = if delta > 0 { positive_btn } else { negative_btn };
    let steps = (delta.unsigned_abs().div_ceil(24)).clamp(1, 16);
    Some((btn, steps))
}

/// 把目标显示器上的归一化坐标（0..=65535）换算成 X11 根窗口像素坐标。
pub fn denormalize_on_display(displays: &[DisplayDesc], display_id: u32, x: u16, y: u16) -> Option<(i32, i32)> {
    let target = displays
        .iter()
        .find(|d| d.id == display_id)
        .or_else(|| displays.iter().find(|d| d.primary))
        .or_else(|| displays.first())?;
    let fx = f64::from(x) / 65535.0;
    let fy = f64::from(y) / 65535.0;
    let px = (target.rect.x + fx * (target.rect.width - 1.0).max(0.0)).round() as i32;
    let py = (target.rect.y + fy * (target.rect.height - 1.0).max(0.0)).round() as i32;
    Some((px, py))
}

/// 计算不超过 `max_width` 且保持比例的输出尺寸（至少 1×1）。
pub fn scaled_size(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (1, 1);
    }
    if max_width == 0 || width <= max_width {
        return (width, height);
    }
    let out_h = ((u64::from(height) * u64::from(max_width)) / u64::from(width)).max(1) as u32;
    (max_width, out_h)
}

/// 把紧凑或带步幅的 BGRA/BGRX 图像复制到紧凑 BGRA [`ScreenFrame`]，超过 `max_width` 时按比例缩小。
pub fn pack_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    max_width: u32,
) -> Option<ScreenFrame> {
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let min_stride = (src_w as usize).checked_mul(4)?;
    if src_stride < min_stride {
        return None;
    }
    let needed = src_stride
        .checked_mul(src_h as usize - 1)?
        .checked_add(min_stride)?;
    if src.len() < needed {
        return None;
    }
    let (dst_w, dst_h) = scaled_size(src_w, src_h, max_width);
    let dst_stride = dst_w as usize * 4;
    let mut data = vec![0u8; dst_stride * dst_h as usize];
    if dst_w == src_w && dst_h == src_h {
        for y in 0..dst_h as usize {
            let s_row = &src[y * src_stride..y * src_stride + dst_stride];
            let d_row = &mut data[y * dst_stride..(y + 1) * dst_stride];
            d_row.copy_from_slice(s_row);
            // X11 24 位根窗口的 alpha 字节可能为 0，统一设为不透明。
            for px in d_row.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
    } else {
        for y in 0..dst_h {
            let sy = (u64::from(y) * u64::from(src_h) / u64::from(dst_h)) as usize;
            let s_row = &src[sy * src_stride..sy * src_stride + min_stride];
            let d_row = &mut data[y as usize * dst_stride..(y as usize + 1) * dst_stride];
            for x in 0..dst_w {
                let sx = (u64::from(x) * u64::from(src_w) / u64::from(dst_w)) as usize;
                let si = sx * 4;
                let di = x as usize * 4;
                d_row[di] = s_row[si];
                d_row[di + 1] = s_row[si + 1];
                d_row[di + 2] = s_row[si + 2];
                d_row[di + 3] = 255;
            }
        }
    }
    Some(ScreenFrame {
        width: dst_w,
        height: dst_h,
        stride: dst_stride,
        data,
    })
}

#[cfg(test)]
mod tests {
    use rf_platform_api::ScreenRect;

    use super::*;

    #[test]
    fn buttons_roundtrip() {
        for b in 1..=5 {
            let x = button_to_x11(b).unwrap();
            assert_eq!(button_from_x11(x), Some(b));
        }
        assert_eq!(button_to_x11(0), None);
        assert_eq!(button_from_x11(4), None);
    }

    #[test]
    fn denormalizes_across_multiple_displays() {
        let displays = vec![
            DisplayDesc {
                id: 1,
                rect: ScreenRect {
                    x: 0.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0,
                },
                primary: true,
            },
            DisplayDesc {
                id: 2,
                rect: ScreenRect {
                    x: 1920.0,
                    y: 0.0,
                    width: 1280.0,
                    height: 720.0,
                },
                primary: false,
            },
        ];
        assert_eq!(denormalize_on_display(&displays, 2, 0, 0), Some((1920, 0)));
        assert_eq!(
            denormalize_on_display(&displays, 2, 65535, 65535),
            Some((3199, 719))
        );
        // 未知显示器编号时回退到主显示器。
        assert_eq!(denormalize_on_display(&displays, 99, 0, 0), Some((0, 0)));
    }

    #[test]
    fn scales_and_sets_opaque_alpha() {
        let src = vec![
            10, 20, 30, 0, 40, 50, 60, 0, 70, 80, 90, 0, 100, 110, 120, 0,
            10, 20, 30, 0, 40, 50, 60, 0, 70, 80, 90, 0, 100, 110, 120, 0,
        ];
        let full = pack_bgra(&src, 4, 2, 16, 1920).unwrap();
        assert_eq!((full.width, full.height), (4, 2));
        assert!(full.data.chunks_exact(4).all(|px| px[3] == 255));

        let half = pack_bgra(&src, 4, 2, 16, 2).unwrap();
        assert_eq!((half.width, half.height), (2, 1));
        assert_eq!(&half.data[0..4], &[10, 20, 30, 255]);
    }
}
