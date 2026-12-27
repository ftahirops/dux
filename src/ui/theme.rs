//! The one place colours live (spec UI-8): a dark theme painted over the
//! whole frame, independent of the terminal's own theme.
//!
//! Truecolor when `COLORTERM` says so (`truecolor` or `24bit`), the nearest
//! 256-colour indexes otherwise, and monochrome (still boxed, selection
//! reversed) when `NO_COLOR` is set. The accent is green-teal; severity is
//! green (ok), amber (warning) and red (critical). No blue or cyan.

use crate::fix::Safety;
use ratatui::style::{Color, Modifier, Style};
use std::sync::OnceLock;

/// How many colours the terminal gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    True,
    Indexed,
    Mono,
}

/// The palette: (truecolor, 256-colour index) for each role.
struct Pal {
    base: (u32, u8),
    panel: (u32, u8),
    zebra: (u32, u8),
    bar: (u32, u8),
    border: (u32, u8),
    text: (u32, u8),
    muted: (u32, u8),
    accent: (u32, u8),
    ok: (u32, u8),
    warn: (u32, u8),
    crit: (u32, u8),
    never: (u32, u8),
    dark: (u32, u8),
}

const PAL: Pal = Pal {
    base: (0x121416, 233),
    panel: (0x1a1d20, 234),
    zebra: (0x202428, 235),
    bar: (0x262a2f, 236),
    border: (0x3a3f44, 239),
    text: (0xd8dcdf, 253),
    muted: (0x8a9096, 245),
    accent: (0x3fb68b, 36),
    ok: (0x7cc46a, 107),
    warn: (0xe0a43a, 179),
    crit: (0xe5534b, 167),
    never: (0xb48ead, 139),
    dark: (0x0e1012, 232),
};

/// What a block of the Disk map holds; each kind has its own colour,
/// all warm or neutral (no blue, no cyan).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Folder,
    Archive,
    Log,
    Media,
    Data,
    Code,
    Other,
    /// The "+N smaller" block.
    Rest,
}

impl Kind {
    #[cfg(test)]
    pub const ALL: [Kind; 8] = [
        Kind::Folder,
        Kind::Archive,
        Kind::Log,
        Kind::Media,
        Kind::Data,
        Kind::Code,
        Kind::Other,
        Kind::Rest,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Folder => "folder",
            Kind::Archive => "archive/backup",
            Kind::Log => "log",
            Kind::Media => "media",
            Kind::Data => "database/system",
            Kind::Code => "text/code",
            Kind::Other => "other file",
            Kind::Rest => "smaller items",
        }
    }
}

/// The colour of each `Kind`, in `Kind::ALL` order.
const KINDS: [(u32, u8); 8] = [
    (0x8fb573, 108),
    (0xa87fc9, 140),
    (0xd9a441, 179),
    (0xd9708f, 168),
    (0xb5654a, 131),
    (0xc4b86a, 143),
    (0x9a948a, 246),
    (0x5d6166, 241),
];

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub depth: Depth,
}

static THEME: OnceLock<Theme> = OnceLock::new();

/// The theme of this process, detected once from the environment.
pub fn t() -> &'static Theme {
    THEME.get_or_init(|| {
        Theme::detect(
            std::env::var("NO_COLOR").ok().as_deref(),
            std::env::var("COLORTERM").ok().as_deref(),
        )
    })
}

impl Theme {
    pub fn detect(no_color: Option<&str>, colorterm: Option<&str>) -> Theme {
        let depth = if no_color.is_some_and(|v| !v.is_empty()) {
            Depth::Mono
        } else if colorterm.is_some_and(|c| {
            let c = c.to_ascii_lowercase();
            c == "truecolor" || c == "24bit"
        }) {
            Depth::True
        } else {
            Depth::Indexed
        };
        Theme { depth }
    }

    fn c(&self, (rgb, idx): (u32, u8)) -> Color {
        match self.depth {
            Depth::True => Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8),
            Depth::Indexed => Color::Indexed(idx),
            Depth::Mono => Color::Reset,
        }
    }

    fn mono(&self) -> bool {
        self.depth == Depth::Mono
    }

    /// The whole frame: base background, normal text.
    pub fn base(&self) -> Style {
        Style::new().bg(self.c(PAL.base)).fg(self.c(PAL.text))
    }
    /// Inside a panel.
    pub fn panel(&self) -> Style {
        Style::new().bg(self.c(PAL.panel)).fg(self.c(PAL.text))
    }
    /// Every other table row.
    pub fn zebra(&self) -> Style {
        Style::new().bg(self.c(PAL.zebra))
    }
    /// The header bar and the tab bar.
    pub fn bar(&self) -> Style {
        Style::new().bg(self.c(PAL.bar)).fg(self.c(PAL.text))
    }
    pub fn border(&self) -> Style {
        Style::new().fg(self.c(PAL.border))
    }
    /// The border of the panel that has the cursor.
    pub fn border_focus(&self) -> Style {
        Style::new().fg(self.c(PAL.accent))
    }
    pub fn title(&self) -> Style {
        Style::new()
            .fg(self.c(PAL.text))
            .add_modifier(Modifier::BOLD)
    }
    pub fn text(&self) -> Style {
        Style::new().fg(self.c(PAL.text))
    }
    pub fn strong(&self) -> Style {
        self.text().add_modifier(Modifier::BOLD)
    }
    pub fn muted(&self) -> Style {
        Style::new().fg(self.c(PAL.muted))
    }
    pub fn accent(&self) -> Style {
        Style::new().fg(self.c(PAL.accent))
    }
    /// Table column headings.
    pub fn header(&self) -> Style {
        let s = Style::new()
            .fg(self.c(PAL.muted))
            .add_modifier(Modifier::BOLD);
        if self.mono() {
            s.add_modifier(Modifier::UNDERLINED)
        } else {
            s
        }
    }
    /// The selected row, the active tab: accent background, dark text.
    pub fn selected(&self) -> Style {
        if self.mono() {
            Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::new()
                .bg(self.c(PAL.accent))
                .fg(self.c(PAL.dark))
                .add_modifier(Modifier::BOLD)
        }
    }
    /// A key in the key bar.
    pub fn key(&self) -> Style {
        if self.mono() {
            Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::new()
                .bg(self.c(PAL.border))
                .fg(self.c(PAL.accent))
                .add_modifier(Modifier::BOLD)
        }
    }
    pub fn ok(&self) -> Style {
        Style::new().fg(self.c(PAL.ok))
    }
    pub fn warn(&self) -> Style {
        Style::new().fg(self.c(PAL.warn))
    }
    pub fn crit(&self) -> Style {
        Style::new().fg(self.c(PAL.crit))
    }
    /// Paths on the never-touch list.
    pub fn never(&self) -> Style {
        Style::new().fg(self.c(PAL.never))
    }
    /// Disk use: green below 85 %, amber to 95 %, red above.
    pub fn severity(&self, pct: f64) -> Style {
        if pct >= 95.0 {
            self.crit()
        } else if pct >= 85.0 {
            self.warn()
        } else {
            self.ok()
        }
    }
    pub fn safety(&self, s: Safety) -> Style {
        match s {
            Safety::Safe => self.ok(),
            Safety::Caution => self.warn(),
            Safety::Risky => self.crit(),
        }
    }
    /// The empty part of a bar.
    pub fn track(&self) -> Style {
        Style::new().fg(self.c(PAL.border))
    }
    /// A Disk map kind as text colour (borders, labels, legend).
    pub fn kind(&self, k: Kind) -> Style {
        Style::new().fg(self.c(KINDS[k as usize]))
    }
    /// A Disk map block too small for a border: filled with its colour.
    pub fn kind_fill(&self, k: Kind) -> Style {
        if self.mono() {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
                .bg(self.c(KINDS[k as usize]))
                .fg(self.c(PAL.dark))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_follows_no_color_and_colorterm() {
        assert_eq!(
            Theme::detect(Some("1"), Some("truecolor")).depth,
            Depth::Mono
        );
        assert_eq!(Theme::detect(Some(""), Some("24bit")).depth, Depth::True);
        assert_eq!(Theme::detect(None, Some("TrueColor")).depth, Depth::True);
        assert_eq!(Theme::detect(None, None).depth, Depth::Indexed);
        assert_eq!(Theme::detect(None, Some("xterm")).depth, Depth::Indexed);
        let m = Theme::detect(Some("1"), None);
        assert_eq!(m.base().bg, Some(Color::Reset));
        assert!(m.selected().add_modifier.contains(Modifier::REVERSED));
        let tc = Theme::detect(None, Some("truecolor"));
        assert_eq!(tc.base().bg, Some(Color::Rgb(0x12, 0x14, 0x16)));
        // Every map kind has a colour of its own and a fill.
        let kinds: std::collections::BTreeSet<_> = Kind::ALL
            .iter()
            .map(|k| format!("{:?}", tc.kind(*k).fg))
            .collect();
        assert_eq!(kinds.len(), Kind::ALL.len());
        assert!(m
            .kind_fill(Kind::Log)
            .add_modifier
            .contains(Modifier::REVERSED));
        assert!(Kind::ALL.iter().all(|k| !k.label().is_empty()));
    }

    /// The accent and every role are warm or neutral: no blue or cyan hue
    /// dominates, in truecolor or in the 256-colour fallback.
    #[test]
    fn no_blue_or_cyan_anywhere() {
        let roles = [
            PAL.base, PAL.panel, PAL.zebra, PAL.bar, PAL.border, PAL.text, PAL.muted, PAL.accent,
            PAL.ok, PAL.warn, PAL.crit, PAL.never, PAL.dark,
        ];
        for (rgb, idx) in roles.into_iter().chain(KINDS) {
            let (r, g, b) = ((rgb >> 16) & 255, (rgb >> 8) & 255, rgb & 255);
            assert!(
                !(b > r + 40 && b > g + 20),
                "{rgb:06x} is blue: the theme must not use blue"
            );
            assert!(
                !(b > r + 60 && g > r + 60 && b + 10 >= g),
                "{rgb:06x} is cyan: the theme must not use cyan"
            );
            assert!(
                ![4u8, 6, 12, 14, 27, 33, 39, 45, 51, 81, 117].contains(&idx),
                "index {idx} is blue or cyan"
            );
        }
        // No view names a colour of its own: every style comes from here.
        let forbidden = [
            concat!("Color", "::Blue"),
            concat!("Color", "::Cyan"),
            concat!("Color", "::LightBlue"),
            concat!("Color", "::LightCyan"),
        ];
        for (name, src) in [
            ("ui.rs", include_str!("../ui.rs")),
            ("views.rs", include_str!("views.rs")),
            ("widgets.rs", include_str!("widgets.rs")),
            ("layout.rs", include_str!("layout.rs")),
            ("map.rs", include_str!("map.rs")),
            ("picks.rs", include_str!("picks.rs")),
            ("refresh.rs", include_str!("refresh.rs")),
        ] {
            for f in forbidden {
                assert!(!src.contains(f), "{name} uses {f}");
            }
            assert!(
                !src.contains(concat!("Color", "::")),
                "{name} names a colour; use ui::theme"
            );
        }
    }
}
