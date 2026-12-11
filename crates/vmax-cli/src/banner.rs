//! Startup banner: the V-max mark (a bold ѵ whose right arm kinks into a level flag) rendered
//! in braille with a cyan → violet → pink gradient, the ѵмαχ wordmark, and a rounded info panel.
//! Respects NO_COLOR and narrow terminals.

use std::path::Path;

pub const LOGO: [&str; 9] = [
    "  ⣿⣿⣿⣷⡀        ⢀⣾⣿⣿⣿⣿⣿⣿⣿⡇",
    "  ⠘⣿⣿⣿⣷⡀      ⢀⣾⣿⡿⠛⠛⠛⠛⠛⠛⠃",
    "   ⠸⣿⣿⣿⣧     ⢀⣾⣿⣿⠃",
    "    ⠹⣿⣿⣿⣧   ⢀⣼⣿⣿⠃",
    "     ⢻⣿⣿⣿⣧  ⣼⣿⣿⠇",
    "      ⢻⣿⣿⣿⣧⣼⣿⣿⠏",
    "      ⠈⢿⣿⣿⣿⣿⣿⡏",
    "       ⠘⣿⣿⣿⣿⡟",
    "        ⠈⠉⠉⠉",
];

/// The name as the banner writes it: Izhitsa, Cyrillic em, Greek alpha and chi.
pub const WORDMARK: &str = "ѵмαχ";

const STOPS: [(f32, (u8, u8, u8)); 3] = [
    (0.0, (34, 211, 238)),
    (0.55, (139, 92, 246)),
    (1.0, (236, 72, 153)),
];

#[derive(Clone, Copy, PartialEq)]
pub enum ColorMode {
    None,
    Ansi256,
    TrueColor,
}

pub fn color_mode() -> ColorMode {
    if std::env::var_os("NO_COLOR").is_some()
        || std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false)
    {
        return ColorMode::None;
    }
    match std::env::var("COLORTERM").unwrap_or_default().as_str() {
        "truecolor" | "24bit" => ColorMode::TrueColor,
        // Windows Terminal (WSL) and most modern terminals support truecolor even without COLORTERM.
        _ if std::env::var_os("WT_SESSION").is_some() || std::env::var("TERM_PROGRAM").is_ok() => {
            ColorMode::TrueColor
        }
        _ => ColorMode::Ansi256,
    }
}

fn lerp(t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    for w in STOPS.windows(2) {
        let ((t0, a), (t1, b)) = (w[0], w[1]);
        if t <= t1 {
            let k = (t - t0) / (t1 - t0);
            let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * k).round() as u8;
            return (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2));
        }
    }
    STOPS[2].1
}

pub fn fg(rgb: (u8, u8, u8), mode: ColorMode) -> String {
    match mode {
        ColorMode::None => String::new(),
        ColorMode::TrueColor => format!("\x1b[38;2;{};{};{}m", rgb.0, rgb.1, rgb.2),
        ColorMode::Ansi256 => {
            let q = |v: u8| ((v as u16 * 5 + 127) / 255) as u8;
            format!(
                "\x1b[38;5;{}m",
                16 + 36 * q(rgb.0) + 6 * q(rgb.1) + q(rgb.2)
            )
        }
    }
}

/// Colour each character of `s` along the gradient; `t0..t1` is the slice of the gradient to use.
pub fn gradient(s: &str, t0: f32, t1: f32, mode: ColorMode) -> String {
    if mode == ColorMode::None {
        return s.to_string();
    }
    let n = s.chars().count().max(2) as f32 - 1.0;
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if c == ' ' {
            out.push(c);
            continue;
        }
        out.push_str(&fg(lerp(t0 + (t1 - t0) * i as f32 / n), mode));
        out.push(c);
    }
    out.push_str("\x1b[0m");
    out
}

pub fn accent(mode: ColorMode) -> String {
    fg(lerp(0.5), mode)
}

fn width() -> usize {
    terminal_size::terminal_size()
        .map(|(w, _)| w.0 as usize)
        .unwrap_or(100)
}

fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        if esc {
            if c == 'm' {
                esc = false;
            }
        } else if c == '\x1b' {
            esc = true;
        } else {
            n += 1;
        }
    }
    n
}

pub struct BannerInfo<'a> {
    pub version: &'a str,
    pub model: &'a str,
    pub mode: &'a str,
    pub sandbox: &'a str,
    pub cwd: &'a Path,
    pub session: &'a str,
    pub resumed: usize,
    pub has_instructions: bool,
}

/// Owned copy of the banner facts, so front-ends can keep it after the runtime is moved.
#[derive(Clone, Debug)]
pub struct OwnedBannerInfo {
    pub version: String,
    pub model: String,
    pub mode: String,
    pub sandbox: String,
    pub cwd: std::path::PathBuf,
    pub session: String,
    pub resumed: usize,
    pub has_instructions: bool,
}

impl OwnedBannerInfo {
    pub fn borrow(&self) -> BannerInfo<'_> {
        BannerInfo {
            version: &self.version,
            model: &self.model,
            mode: &self.mode,
            sandbox: &self.sandbox,
            cwd: &self.cwd,
            session: &self.session,
            resumed: self.resumed,
            has_instructions: self.has_instructions,
        }
    }
}

pub fn render(info: &BannerInfo) -> String {
    let mode = color_mode();
    let (b, d, r) = if mode == ColorMode::None {
        ("", "", "")
    } else {
        ("\x1b[1m", "\x1b[2m", "\x1b[0m")
    };
    let home = dirs_home();
    let cwd = match &home {
        Some(h) if info.cwd.starts_with(h) => {
            format!("~/{}", info.cwd.strip_prefix(h).unwrap().display())
        }
        _ => info.cwd.display().to_string(),
    };
    let cwd = cwd.trim_end_matches('/').to_string();
    let session = if info.resumed > 0 {
        format!(
            "{} {d}(resumed · {} messages){r}",
            info.session, info.resumed
        )
    } else {
        info.session.to_string()
    };
    let title = format!(
        "{}  {d}v{}{r}",
        gradient(WORDMARK, 0.0, 1.0, mode).replace("\x1b[38", &format!("{b}\x1b[38")),
        info.version
    );
    let rows: Vec<String> = vec![
        String::new(),
        title,
        format!("{d}secure · model-agnostic coding agent{r}"),
        String::new(),
        format!("{d}model   {r} {}", info.model),
        format!(
            "{d}mode    {r} {} {d}·{r} sandbox {}",
            info.mode, info.sandbox
        ),
        format!("{d}cwd     {r} {cwd}"),
        format!("{d}session {r} {session}"),
        String::new(),
    ];
    let w = width();
    let acc = accent(mode);
    let logo_w = LOGO.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    let text_w = rows.iter().map(|s| visible_len(s)).max().unwrap_or(0);
    let mut out = String::new();

    if w >= logo_w + text_w + 10 {
        // Full banner: logo beside the info panel, inside a rounded frame.
        let inner = logo_w + 4 + text_w + 2;
        out += &format!("{acc}╭{}╮{r}\n", "─".repeat(inner + 2));
        for (i, l) in LOGO.iter().enumerate() {
            let pad = logo_w - l.chars().count();
            let logo = gradient(&format!("{l}{}", " ".repeat(pad)), 0.0, 1.0, mode);
            let text = rows.get(i).cloned().unwrap_or_default();
            let tpad = text_w - visible_len(&text);
            out += &format!(
                "{acc}│{r}  {logo}    {text}{}  {acc}│{r}\n",
                " ".repeat(tpad)
            );
        }
        out += &format!("{acc}╰{}╯{r}\n", "─".repeat(inner + 2));
    } else {
        // Narrow terminal: compact one-glyph banner.
        out += &format!("{} {}\n", gradient("ѵ", 0.3, 0.3, mode), rows[1]);
        for row in &rows[4..8] {
            out += &format!("  {row}\n");
        }
    }
    if !info.has_instructions && info.resumed == 0 {
        out += &format!(
            "\n {b}Tips{r}\n {d}1.{r} Run {acc}/init{r} to create a VMAX.md with your build & test commands\n {d}2.{r} Use {acc}/plan{r} to explore read-only and approve a plan before any edits\n {d}3.{r} Ask for a task, a fix, or a question about the code — {acc}/help{r} lists everything\n"
        );
    } else {
        out += &format!(" {d}/help for commands · ctrl+c interrupts · ctrl+d exits{r}\n");
    }
    out
}

fn dirs_home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(std::path::PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(s: &str) -> String {
        let mut out = String::new();
        let mut esc = false;
        for c in s.chars() {
            if esc {
                esc = c != 'm';
            } else if c == '\x1b' {
                esc = true;
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn banner_shows_the_mark_and_wordmark_in_a_closed_frame() {
        let info = BannerInfo {
            version: "9.9.9",
            model: "anthropic/claude-x",
            mode: "default",
            sandbox: "bubblewrap",
            cwd: Path::new("/tmp/project"),
            session: "abcd1234",
            resumed: 0,
            has_instructions: true,
        };
        let out = plain(&render(&info));
        assert!(out.contains("ѵмαχ  v9.9.9"), "{out}");
        assert!(out.contains(LOGO[0].trim()));
        // every framed line is the same width, so the box closes
        let framed: Vec<usize> = out
            .lines()
            .filter(|l| l.starts_with(['╭', '│', '╰']))
            .map(|l| l.chars().count())
            .collect();
        assert_eq!(framed.len(), LOGO.len() + 2);
        assert!(framed.iter().all(|w| *w == framed[0]), "{out}");
    }
}
