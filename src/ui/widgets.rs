//! The panel language every screen shares: rounded boxes with a bold title
//! and a right-aligned summary, tables whose columns are fitted to the
//! width (least important dropped first), sizes right-aligned, paths cut in
//! the middle, bars with eighth blocks, centred modal boxes and a key bar
//! that wraps. Mouse hit zones are recorded while drawing.

use super::theme::t;
use crossterm::event::KeyCode;
use ratatui::{
    layout::{Alignment, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Paragraph, Wrap},
    Frame,
};

// ------------------------------------------------------------ hit zones ---

/// Which selection a list's rows move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    /// The main list of a screen (`App::sel[screen]`).
    Screen(usize),
    /// The folders of an open project page.
    Project,
    /// The read-only cleaner explanations.
    Cleaners,
}

/// What a mouse click on a drawn area means.
#[derive(Clone, Debug, PartialEq)]
pub enum Hit {
    View(usize),
    Group(usize),
    DSub(usize),
    Key(KeyCode),
    /// Data rows of a list: row `y - area.y` is item `offset + y - area.y`.
    Rows {
        list: List,
        offset: usize,
        count: usize,
    },
    Card(usize),
    Banner,
    /// The pick column of a list's data rows (laid out as `Rows`).
    Pick {
        list: List,
        offset: usize,
        count: usize,
    },
    /// Block `k` of the Disk map on the last frame (`App::map_tiles`).
    MapTile(usize),
    /// The Disk map outside every block: goes up.
    MapOut,
    /// A folder of the Disk map's breadcrumb.
    Crumb(String),
}

/// The item a click at `row` hits in a list drawn at `area`.
pub fn row_index(area: Rect, offset: usize, count: usize, row: u16) -> Option<usize> {
    if row < area.y || row >= area.y + area.height {
        return None;
    }
    let i = offset + usize::from(row - area.y);
    (i < count).then_some(i)
}

pub fn contains(r: Rect, col: u16, row: u16) -> bool {
    col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
}

// ----------------------------------------------------------------- text ---

/// Display width of a string.
pub fn width(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        Line::raw(s).width()
    }
}

fn char_width(c: char) -> usize {
    if c.is_ascii() {
        1
    } else {
        let mut b = [0u8; 4];
        Span::raw(&*c.encode_utf8(&mut b)).width()
    }
}

/// Control characters (from odd file names) become spaces.
pub fn printable(s: &str) -> String {
    if s.chars().any(char::is_control) {
        s.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    } else {
        s.to_string()
    }
}

/// Cut at the end with "…" so it fits `max` columns.
pub fn trunc_end(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if w + cw > max - 1 {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// Cut in the middle with "…" so it fits `max` columns: both ends of a
/// path stay readable.
pub fn trunc_mid(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    if max < 8 {
        return trunc_end(s, max);
    }
    let tail_w = (max - 1) / 2;
    let head_w = max - 1 - tail_w;
    let mut head = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if w + cw > head_w {
            break;
        }
        head.push(c);
        w += cw;
    }
    let mut tail: Vec<char> = Vec::new();
    let mut w = 0;
    for c in s.chars().rev() {
        let cw = char_width(c);
        if w + cw > tail_w {
            break;
        }
        tail.push(c);
        w += cw;
    }
    head.push('…');
    head.extend(tail.into_iter().rev());
    head
}

/// Pad or cut to exactly `w` columns.
pub fn pad(s: &str, w: usize) -> String {
    let s = trunc_end(s, w);
    let n = w.saturating_sub(width(&s));
    format!("{s}{}", " ".repeat(n))
}

// ----------------------------------------------------------------- bars ---

const EIGHTHS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];

/// A bar `w` columns wide, filled to `frac` with eighth blocks.
pub fn bar_spans(frac: f64, w: usize, fill: Style) -> Vec<Span<'static>> {
    if w == 0 {
        return Vec::new();
    }
    let eighths = (frac.clamp(0.0, 1.0) * (w * 8) as f64).round() as usize;
    let full = eighths / 8;
    let part = EIGHTHS[eighths % 8];
    let used = full + usize::from(!part.is_empty());
    vec![
        Span::styled(format!("{}{part}", "█".repeat(full)), fill),
        Span::styled("░".repeat(w.saturating_sub(used)), t().track()),
    ]
}

// --------------------------------------------------------------- panels ---

/// A rounded panel: bold title on the left of the top border, a summary
/// right-aligned. Both are cut to fit `area_w`.
pub fn panel(title: &str, right: &str, area_w: u16, focus: bool) -> Block<'static> {
    let border = if focus {
        t().border_focus()
    } else {
        t().border()
    };
    framed(title, right, area_w, border)
}

/// A panel with its border in a severity colour (alerts, confirmations).
pub fn framed(title: &str, right: &str, area_w: u16, border: Style) -> Block<'static> {
    let room = usize::from(area_w).saturating_sub(4);
    let right = if right.is_empty() || width(right) + width(title) + 6 > room {
        String::new()
    } else {
        right.to_string()
    };
    let title_room = room.saturating_sub(if right.is_empty() {
        0
    } else {
        width(&right) + 3
    });
    let mut b = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .style(t().panel());
    if !title.is_empty() && title_room > 2 {
        b = b.title(Line::from(Span::styled(
            format!(" {} ", trunc_end(&printable(title), title_room - 2)),
            t().title(),
        )));
    }
    if !right.is_empty() {
        b = b.title_top(
            Line::from(Span::styled(
                format!(" {} ", printable(&right)),
                t().muted(),
            ))
            .alignment(Alignment::Right),
        );
    }
    b
}

/// A key/value line of a detail panel: the key muted and aligned.
pub fn kv(k: &str, v: impl Into<String>) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{k:<11} "), t().muted()),
        Span::styled(printable(&v.into()), t().text()),
    ])
}

/// A centred modal box tall enough for its wrapped text; the border
/// colour says how risky the action is.
pub fn modal(f: &mut Frame, area: Rect, title: &str, lines: Vec<Line<'static>>, border: Style) {
    let w = area.width.saturating_sub(4).clamp(1, 100).min(area.width);
    let inner = usize::from(w.saturating_sub(4)).max(1);
    let need: usize = lines.iter().map(|l| l.width().div_ceil(inner).max(1)).sum();
    let h = u16::try_from(need + 2).unwrap_or(u16::MAX).min(area.height);
    let r = super::layout::centered(area, w, h);
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            framed(title, "", r.width, border).padding(ratatui::widgets::Padding::horizontal(1)),
        ),
        r,
    );
}

// -------------------------------------------------------------- columns ---

/// One table column: its heading, its width (the minimum for a flexible
/// column), alignment, how to cut text and how important it is (lower
/// priorities are dropped first on narrow terminals).
#[derive(Clone, Copy, Debug)]
pub struct Col {
    pub head: &'static str,
    pub w: u16,
    pub flex: bool,
    pub right: bool,
    pub mid: bool,
    pub prio: u8,
}

pub const fn col(head: &'static str, w: u16) -> Col {
    Col {
        head,
        w,
        flex: false,
        right: false,
        mid: false,
        prio: 5,
    }
}

impl Col {
    /// Right-aligned (sizes, counts).
    pub const fn r(mut self) -> Col {
        self.right = true;
        self
    }
    /// Takes the width left over.
    pub const fn flex(mut self) -> Col {
        self.flex = true;
        self
    }
    /// A path: cut in the middle.
    pub const fn mid(mut self) -> Col {
        self.mid = true;
        self
    }
    pub const fn p(mut self, prio: u8) -> Col {
        self.prio = prio;
        self
    }
}

/// Columns of this priority or more are core: they are kept while
/// flexible columns can still shrink.
pub const CORE: u8 = 5;
/// The narrowest a flexible column shrinks to before core columns go.
const FLEX_MIN: u16 = 8;

/// The columns that fit `avail` columns, with their widths: the least
/// important columns go first, then flexible ones shrink, then core ones
/// go from the right (flexible ones last); flexible ones share what is
/// left.
pub fn fit_cols(cols: &[Col], avail: u16) -> Vec<(usize, u16)> {
    let soft = |c: &Col| if c.flex { c.w.min(FLEX_MIN) } else { c.w };
    let gaps = |keep: &[usize]| keep.len().saturating_sub(1) as u16;
    let full = |keep: &[usize]| keep.iter().map(|&i| cols[i].w).sum::<u16>() + gaps(keep);
    let least = |keep: &[usize]| keep.iter().map(|&i| soft(&cols[i])).sum::<u16>() + gaps(keep);
    let mut keep: Vec<usize> = (0..cols.len()).collect();
    while keep.len() > 1 && full(&keep) > avail {
        // The least important non-core column; among equals the rightmost.
        if let Some((pos, _)) = keep
            .iter()
            .enumerate()
            .filter(|(_, &i)| cols[i].prio < CORE)
            .min_by_key(|(p, &i)| (cols[i].prio, std::cmp::Reverse(*p)))
        {
            keep.remove(pos);
            continue;
        }
        if least(&keep) <= avail {
            break;
        }
        let pos = keep
            .iter()
            .rposition(|&i| !cols[i].flex)
            .unwrap_or(keep.len() - 1);
        keep.remove(pos);
    }
    let mut out: Vec<(usize, u16)> = keep.iter().map(|&i| (i, soft(&cols[i]))).collect();
    let u = least(&keep);
    if u > avail {
        if let Some(o) = out.first_mut() {
            o.1 = avail;
        }
        return out;
    }
    let mut extra = avail - u;
    let flex: Vec<usize> = (0..out.len()).filter(|&k| cols[out[k].0].flex).collect();
    // Flexible columns first grow back to their own width...
    for &k in &flex {
        let add = (cols[out[k].0].w - out[k].1).min(extra);
        out[k].1 += add;
        extra -= add;
    }
    // ...then share the rest.
    if !flex.is_empty() {
        let each = extra / flex.len() as u16;
        let mut rest = extra % flex.len() as u16;
        for k in flex {
            out[k].1 += each + u16::from(rest > 0);
            rest = rest.saturating_sub(1);
        }
    }
    out
}

/// One table cell.
#[derive(Clone, Debug)]
pub enum Cx {
    T(String),
    /// "30.5% ████▌░░░": the percentage then a bar filled to `fill`.
    Bar {
        pct: f64,
        fill: f64,
        style: Style,
    },
}

pub fn tx(s: impl Into<String>) -> Cx {
    Cx::T(s.into())
}

/// The cell drawn into a column `w` wide.
pub fn cell_line(c: &Cx, col: &Col, w: u16) -> Line<'static> {
    let w = usize::from(w);
    let cut = |s: &str| {
        let s = printable(s);
        if col.mid {
            trunc_mid(&s, w)
        } else {
            trunc_end(&s, w)
        }
    };
    let line = match c {
        Cx::T(s) => Line::from(cut(s)),
        Cx::Bar { pct, fill, style } => {
            let p = format!("{pct:>5.1}%");
            if w < 9 {
                return Line::from(Span::styled(trunc_end(p.trim_start(), w), *style))
                    .alignment(Alignment::Right);
            }
            let mut spans = vec![Span::styled(p, t().text()), Span::raw(" ")];
            spans.extend(bar_spans(*fill, w - 7, *style));
            return Line::from(spans);
        }
    };
    if col.right {
        line.alignment(Alignment::Right)
    } else {
        line
    }
}

// -------------------------------------------------------------- key bar ---

/// One key of the key bar. `keep` ones are never dropped.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KeyItem {
    pub key: &'static str,
    pub name: &'static str,
    pub keep: bool,
}

pub fn key_w(k: &KeyItem) -> u16 {
    (width(k.key) + width(k.name) + 5) as u16
}

/// Lay the keys out on at most `max_lines` lines of `width` columns: the
/// ones that do not fit are dropped from the end, never the `keep` ones.
/// Returns, per line, the items with their x offset.
pub fn layout_keys(items: &[KeyItem], width: u16, max_lines: usize) -> Vec<Vec<(KeyItem, u16)>> {
    let mut items: Vec<KeyItem> = items.to_vec();
    loop {
        let mut lines: Vec<Vec<(KeyItem, u16)>> = vec![Vec::new()];
        let mut x = 0u16;
        for k in &items {
            let w = key_w(k);
            if x > 0 && x + w > width {
                lines.push(Vec::new());
                x = 0;
            }
            if let Some(l) = lines.last_mut() {
                l.push((*k, x));
            }
            x += w;
        }
        if lines.len() <= max_lines.max(1) {
            return lines;
        }
        match items.iter().rposition(|k| !k.keep) {
            Some(i) => {
                items.remove(i);
            }
            None => {
                // Only kept keys left: cut the line, they still lead it.
                lines.truncate(max_lines.max(1));
                return lines;
            }
        }
    }
}

/// The keys a key-bar label sends, each with its column range in the
/// label chip: "←→" is two zones, "+/-" too.
pub fn key_zones(k: &str) -> Vec<(u16, u16, KeyCode)> {
    let one = |c: KeyCode| vec![(0, u16::MAX, c)];
    match k {
        "Enter" => one(KeyCode::Enter),
        "Esc" => one(KeyCode::Esc),
        "Space" => one(KeyCode::Char(' ')),
        "←→" => vec![(0, 2, KeyCode::Left), (2, u16::MAX, KeyCode::Right)],
        "+/-" => vec![
            (0, 3, KeyCode::Char('+')),
            (3, u16::MAX, KeyCode::Char('-')),
        ],
        _ => {
            let mut c = k.chars();
            match (c.next(), c.next()) {
                (Some(ch), None) => one(KeyCode::Char(ch)),
                _ => Vec::new(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_fits_and_keeps_both_ends() {
        assert_eq!(trunc_end("abcdef", 4), "abc…");
        assert_eq!(trunc_end("abc", 4), "abc");
        assert_eq!(trunc_end("abc", 0), "");
        let m = trunc_mid("/var/lib/docker/overlay2/abcdef/diff", 16);
        assert_eq!(width(&m), 16);
        assert!(m.starts_with("/var/lib") && m.ends_with("/diff") && m.contains('…'));
        assert_eq!(trunc_mid("short", 16), "short");
        assert_eq!(width(&trunc_mid("ééééééééééééééé", 9)), 9);
        assert_eq!(pad("ab", 4), "ab  ");
        assert_eq!(printable("a\nb\x1b"), "a b ");
    }

    #[test]
    fn columns_drop_least_important_first_and_flex_fills() {
        let cols = [
            col("size", 10).r(),
            col("bar", 16).p(2),
            col("items", 9).r().p(1),
            col("name", 20).flex(),
        ];
        let f = fit_cols(&cols, 100);
        assert_eq!(f.len(), 4);
        assert_eq!(f.iter().map(|x| x.1).sum::<u16>() + 3, 100);
        let f = fit_cols(&cols, 50);
        assert_eq!(f.iter().map(|x| x.0).collect::<Vec<_>>(), vec![0, 1, 3]);
        let f = fit_cols(&cols, 30);
        assert_eq!(
            f,
            vec![(0, 10), (3, 19)],
            "the name shrinks before core goes"
        );
        let f = fit_cols(&cols, 15);
        assert_eq!(f, vec![(3, 15)], "the name is the last to go");
        let f = fit_cols(&cols, 5);
        assert_eq!(f, vec![(3, 5)]);
        let f = fit_cols(&[col("a", 4), col("b", 4)], 20);
        assert_eq!(f, vec![(0, 4), (1, 4)], "no flex: extra stays blank");
    }

    #[test]
    fn bars_and_cells() {
        let s: String = bar_spans(0.5, 10, Style::new())
            .iter()
            .map(|s| s.content.to_string())
            .collect();
        assert_eq!(s, "█████░░░░░");
        let s: String = bar_spans(0.06, 10, Style::new())
            .iter()
            .map(|s| s.content.to_string())
            .collect();
        assert_eq!(width(&s), 10);
        assert!(bar_spans(1.0, 0, Style::new()).is_empty());
        let c = col("size", 10).r();
        assert_eq!(
            cell_line(&tx("1.0 GiB"), &c, 10).alignment,
            Some(Alignment::Right)
        );
        let b = Cx::Bar {
            pct: 30.5,
            fill: 0.3,
            style: Style::new(),
        };
        assert_eq!(cell_line(&b, &c, 16).width(), 16);
        assert_eq!(cell_line(&b, &c, 6).width(), 5);
        assert_eq!(
            cell_line(&tx("/a/b/c/d/e/f/g"), &col("p", 8).mid(), 8).width(),
            8
        );
    }

    #[test]
    fn key_bar_wraps_then_drops_but_keeps_help_and_quit() {
        let k = |key, name, keep| KeyItem { key, name, keep };
        let items = [
            k("?", "Help", true),
            k("A", "Apply", true),
            k("s", "All SAFE", false),
            k("a", "All but RISKY", false),
            k("c", "Clear", false),
            k("R", "Rescan", false),
            k("q", "Quit", true),
        ];
        let one = layout_keys(&items, 200, 1);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].len(), 7);
        let two = layout_keys(&items, 56, 2);
        assert_eq!(two.len(), 2);
        assert_eq!(two.iter().map(Vec::len).sum::<usize>(), 7);
        let tight = layout_keys(&items, 34, 1);
        let keys: Vec<&str> = tight[0].iter().map(|(k, _)| k.key).collect();
        assert_eq!(keys, vec!["?", "A", "q"]);
        assert_eq!(key_zones("←→")[1].2, KeyCode::Right);
        assert_eq!(key_zones("+/-")[1].2, KeyCode::Char('-'));
        assert!(key_zones("Bad").is_empty());
        assert_eq!(row_index(Rect::new(0, 5, 10, 3), 20, 22, 6), Some(21));
        assert_eq!(row_index(Rect::new(0, 5, 10, 3), 20, 22, 7), None);
        assert_eq!(row_index(Rect::new(0, 5, 10, 3), 20, 22, 4), None);
    }
}
