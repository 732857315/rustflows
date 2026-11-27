//! 与系统 API 无关的换算：换行符、滚轮单位、采集尺寸。

/// 线上的滚轮单位是像素：滚轮转动一格约为 40 像素（与控制端界面的约定一致）。
/// Windows 用 `WHEEL_DELTA` = 120 表示一格。
const WHEEL_DELTA_PER_PIXEL: i32 = 3;

/// 线上的文字统一用 `\n` 换行；Windows 剪贴板约定用 `\r\n`。
pub fn to_crlf(text: &str) -> String {
    let unix = from_crlf(text);
    let mut out = String::with_capacity(unix.len() + unix.len() / 32);
    for (i, line) in unix.split('\n').enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(line);
    }
    out
}

/// `\r\n` → `\n`。
pub fn from_crlf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// 像素 → Windows 滚轮量。线上正值表示内容向下/向右移动（向上/向左滚动），
/// Windows 的竖直滚轮正值为向上滚，水平滚轮正值为向右滚。
pub fn wheel_to_windows(dx: i32, dy: i32) -> (i32, i32) {
    (
        dx.saturating_mul(-WHEEL_DELTA_PER_PIXEL),
        dy.saturating_mul(WHEEL_DELTA_PER_PIXEL),
    )
}

/// Windows 竖直滚轮量 → 像素。
pub fn wheel_from_windows(delta: i16) -> i32 {
    i32::from(delta) / WHEEL_DELTA_PER_PIXEL
}

/// Windows 水平滚轮量 → 像素。
pub fn hwheel_from_windows(delta: i16) -> i32 {
    -i32::from(delta) / WHEEL_DELTA_PER_PIXEL
}

/// 输出尺寸：宽不超过 `max_width`，保持比例，宽高取偶数（视频编码器要求）。
pub fn output_size(width: i32, height: i32, max_width: u32) -> (i32, i32) {
    let max = i32::try_from(max_width.max(2)).unwrap_or(i32::MAX);
    let w = width.min(max).max(2);
    let h = (i64::from(height) * i64::from(w) / i64::from(width.max(1))).max(2) as i32;
    (w & !1, h & !1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_sizes_are_even_and_scaled() {
        assert_eq!(output_size(3840, 2160, 1920), (1920, 1080));
        assert_eq!(output_size(1366, 768, 1920), (1366, 768));
        assert_eq!(output_size(1365, 767, 4000), (1364, 766));
        assert_eq!(output_size(2560, 1600, 1280), (1280, 800));
    }

    #[test]
    fn line_endings() {
        assert_eq!(to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(to_crlf("尾行\n"), "尾行\r\n");
        assert_eq!(from_crlf("a\r\nb\r\n"), "a\nb\n");
        assert_eq!(from_crlf(&to_crlf("x\ny")), "x\ny");
        assert_eq!(to_crlf(""), "");
    }

    #[test]
    fn wheel_units() {
        // 一格 = 40 像素 = 120。
        assert_eq!(wheel_to_windows(0, 40), (0, 120));
        assert_eq!(wheel_to_windows(40, 0), (-120, 0));
        assert_eq!(wheel_from_windows(120), 40);
        assert_eq!(wheel_from_windows(-240), -80);
        assert_eq!(hwheel_from_windows(120), -40);
        // 来回换算保持方向。
        let (h, v) = wheel_to_windows(-7, 13);
        assert_eq!(
            (hwheel_from_windows(h as i16), wheel_from_windows(v as i16)),
            (-7, 13)
        );
    }
}
