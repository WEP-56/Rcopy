//! 颜色格式转换：HEX / RGB / HSL / HSV / CMYK

pub fn hex(r: u8, g: u8, b: u8) -> String {
    format!("#{:02X}{:02X}{:02X}", r, g, b)
}

pub fn rgb(r: u8, g: u8, b: u8) -> String {
    format!("rgb({}, {}, {})", r, g, b)
}

/// (h 0-360, s 0-100, l 0-100)
pub fn to_hsl(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let (rf, gf, bf) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let l = (max + min) / 2.0;
    if (max - min).abs() < f64::EPSILON {
        return (0.0, 0.0, l * 100.0);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = hue_of(rf, gf, bf, max, d);
    (h, s * 100.0, l * 100.0)
}

/// (h 0-360, s 0-100, v 0-100)
pub fn to_hsv(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let (rf, gf, bf) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let s = if max <= 0.0 { 0.0 } else { d / max };
    let h = if d.abs() < f64::EPSILON { 0.0 } else { hue_of(rf, gf, bf, max, d) };
    (h, s * 100.0, max * 100.0)
}

fn hue_of(rf: f64, gf: f64, bf: f64, max: f64, d: f64) -> f64 {
    let h = if (max - rf).abs() < f64::EPSILON {
        (gf - bf) / d + if gf < bf { 6.0 } else { 0.0 }
    } else if (max - gf).abs() < f64::EPSILON {
        (bf - rf) / d + 2.0
    } else {
        (rf - gf) / d + 4.0
    };
    h * 60.0
}

/// (c, m, y, k 各 0-100)
pub fn to_cmyk(r: u8, g: u8, b: u8) -> (f64, f64, f64, f64) {
    let (rf, gf, bf) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    let k = 1.0 - rf.max(gf).max(bf);
    if k >= 1.0 {
        return (0.0, 0.0, 0.0, 100.0);
    }
    let c = (1.0 - rf - k) / (1.0 - k);
    let m = (1.0 - gf - k) / (1.0 - k);
    let y = (1.0 - bf - k) / (1.0 - k);
    (c * 100.0, m * 100.0, y * 100.0, k * 100.0)
}

pub fn hsv_to_rgb(h: f64, s: f64, v: f64) -> (u8, u8, u8) {
    let h = ((h % 360.0) + 360.0) % 360.0;
    let s = (s / 100.0).clamp(0.0, 1.0);
    let v = (v / 100.0).clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (rf, gf, bf) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((rf + m) * 255.0).round() as u8,
        ((gf + m) * 255.0).round() as u8,
        ((bf + m) * 255.0).round() as u8,
    )
}

/// 按配置格式序号输出颜色字符串
pub fn format(fmt: u8, r: u8, g: u8, b: u8) -> String {
    match fmt {
        1 => rgb(r, g, b),
        2 => {
            let (h, s, l) = to_hsl(r, g, b);
            format!("hsl({:.0}, {:.0}%, {:.0}%)", h, s, l)
        }
        3 => {
            let (h, s, v) = to_hsv(r, g, b);
            format!("hsv({:.0}, {:.0}%, {:.0}%)", h, s, v)
        }
        4 => {
            let (c, m, y, k) = to_cmyk(r, g, b);
            format!("cmyk({:.0}%, {:.0}%, {:.0}%, {:.0}%)", c, m, y, k)
        }
        _ => hex(r, g, b),
    }
}

/// 解析 "#RGB" / "#RRGGBB" / "RRGGBB"
pub fn parse_hex(s: &str) -> Option<(u8, u8, u8)> {
    let t = s.trim().trim_start_matches('#');
    match t.len() {
        6 => {
            let v = u32::from_str_radix(t, 16).ok()?;
            Some((((v >> 16) & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (v & 0xFF) as u8))
        }
        3 => {
            let v = u32::from_str_radix(t, 16).ok()?;
            let (r, g, b) = (((v >> 8) & 0xF) as u8, ((v >> 4) & 0xF) as u8, (v & 0xF) as u8);
            Some((r * 17, g * 17, b * 17))
        }
        _ => None,
    }
}
