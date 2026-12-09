//! Colours of the full-screen UI, matching the banner's cyan → violet → pink gradient.

use ratatui::style::Color;

pub const ACCENT: Color = Color::Rgb(34, 211, 238);
pub const VIOLET: Color = Color::Rgb(167, 139, 250);
pub const PINK: Color = Color::Rgb(244, 114, 182);
pub const TEXT: Color = Color::Rgb(226, 228, 236);
pub const DIM: Color = Color::Rgb(128, 132, 148);
pub const FAINT: Color = Color::Rgb(78, 82, 96);
pub const GREEN: Color = Color::Rgb(74, 222, 128);
pub const RED: Color = Color::Rgb(248, 113, 113);
pub const YELLOW: Color = Color::Rgb(250, 204, 21);
pub const CODE: Color = Color::Rgb(229, 192, 123);
pub const USER_BG: Color = Color::Rgb(36, 38, 50);
pub const ADD_BG: Color = Color::Rgb(18, 56, 34);
pub const DEL_BG: Color = Color::Rgb(70, 24, 32);

/// Stable per-agent colour for teammate tags.
pub fn agent_color(name: &str) -> Color {
    const P: [Color; 7] = [
        Color::Rgb(56, 189, 248),
        Color::Rgb(167, 139, 250),
        Color::Rgb(244, 114, 182),
        Color::Rgb(52, 211, 153),
        Color::Rgb(251, 191, 36),
        Color::Rgb(129, 140, 248),
        Color::Rgb(45, 212, 191),
    ];
    let h = name
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    P[h as usize % P.len()]
}

/// Interpolate along the brand gradient (t in 0..1).
pub fn gradient(t: f64) -> Color {
    let stops = [
        (34.0, 211.0, 238.0),
        (167.0, 139.0, 250.0),
        (244.0, 114.0, 182.0),
    ];
    let t = t.clamp(0.0, 1.0) * 2.0;
    let (a, b, f) = if t < 1.0 {
        (stops[0], stops[1], t)
    } else {
        (stops[1], stops[2], t - 1.0)
    };
    let m = |x: f64, y: f64| (x + (y - x) * f).round() as u8;
    Color::Rgb(m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}
