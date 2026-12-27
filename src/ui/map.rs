//! View 2, the Disk map: the folder of view 1 as a treemap (WinDirStat
//! style). Each child is a block whose area is its share of the folder,
//! laid out with the squarified algorithm so blocks stay close to square
//! (a terminal cell is about twice as tall as wide, which the layout takes
//! into account). Blocks big enough get a box border, smaller ones are
//! filled with their colour; each is labelled with its name, size and share
//! when that fits and coloured by kind (folder, archive, log, media,
//! database, text, other), with a legend. On small terminals fewer, bigger
//! blocks are shown and the tail is one "+N smaller" block.
//!
//! Under the map a box lists the hovered or selected block's breakdown.
//! A breadcrumb on top goes up with a click. Arrows or h j k l move
//! between blocks by where they are on screen; Enter or a click opens a
//! folder (a file shows its details); Esc, Backspace or a click outside
//! every block goes up. The map shares the folder, the cursor and the picks
//! with view 1, so switching 1 <-> 2 keeps the place.

use super::{
    human,
    theme::{t, Kind},
    widgets::{self, col, panel, tx, Cx, Hit},
    App, Entry, ListView, Overlay, BROWSE,
};
use crossterm::event::KeyCode;
use ratatui::{
    prelude::*,
    widgets::{Block, BorderType, Paragraph},
};

/// A terminal cell is about this many times as tall as it is wide.
const CELL_ASPECT: f64 = 2.0;
/// The fewest cells a block should get before the tail is grouped.
const MIN_CELLS: f64 = 12.0;
/// The most blocks shown at once, however big the terminal.
const MAX_TILES: usize = 150;

/// One block of the map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tile {
    /// `App::entries[i]`.
    Entry(usize),
    /// The smallest entries, `App::entries[first..first + count]`, as one block.
    Rest {
        first: usize,
        count: usize,
        bytes: u64,
    },
}

/// A rectangle with float edges. Neighbours share the exact same edge
/// value, so rounding both gives the same cell: no gap, no overlap.
#[derive(Clone, Copy, Debug, Default)]
struct Edges {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

/// The worst aspect ratio of a row of `areas` (summing to `sum`) laid
/// along a side of length `side`.
fn worst(areas: &[f64], sum: f64, side: f64) -> f64 {
    if sum <= 0.0 || side <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = side * side;
    let sum2 = sum * sum;
    areas
        .iter()
        .filter(|a| **a > 0.0)
        .map(|&a| (s2 * a / sum2).max(sum2 / (s2 * a)))
        .fold(0.0, f64::max)
}

/// Squarified treemap (Bruls, Huizing and van Wijk, 2000) of `sizes` in
/// `area`. Returns one rectangle per size, in input order; zero sizes, and
/// blocks too small to get a cell, get an empty rectangle. The rectangles
/// never overlap and never leave `area`; when any size is positive they
/// tile it completely, each with an area proportional to its size (up to
/// rounding to whole cells).
pub(crate) fn squarify(sizes: &[u64], area: Rect) -> Vec<Rect> {
    let mut out = vec![Rect::default(); sizes.len()];
    let mut order: Vec<usize> = (0..sizes.len()).filter(|&i| sizes[i] > 0).collect();
    if order.is_empty() || area.width == 0 || area.height == 0 {
        return out;
    }
    order.sort_by(|&a, &b| sizes[b].cmp(&sizes[a]).then(a.cmp(&b)));
    let total: f64 = order.iter().map(|&i| sizes[i] as f64).sum();
    let (w, h) = (f64::from(area.width), f64::from(area.height) * CELL_ASPECT);
    let scale = w * h / total;
    let areas: Vec<f64> = order.iter().map(|&i| sizes[i] as f64 * scale).collect();
    let mut free = Edges {
        x0: 0.0,
        y0: 0.0,
        x1: w,
        y1: h,
    };
    let mut edges = vec![Edges::default(); order.len()];
    let mut i = 0;
    while i < areas.len() {
        let (fw, fh) = (free.x1 - free.x0, free.y1 - free.y0);
        let side = fw.min(fh);
        let mut j = i + 1;
        let mut sum = areas[i];
        let mut best = worst(&areas[i..j], sum, side);
        while j < areas.len() {
            let s = sum + areas[j];
            let wr = worst(&areas[i..=j], s, side);
            if wr > best {
                break;
            }
            best = wr;
            sum = s;
            j += 1;
        }
        let last = j == areas.len();
        if fw >= fh {
            // A column on the left of the free space.
            let x1 = if last || fh <= 0.0 {
                free.x1
            } else {
                (free.x0 + sum / fh).min(free.x1)
            };
            let mut y = free.y0;
            for k in i..j {
                let y1 = if k + 1 == j {
                    free.y1
                } else {
                    (y + areas[k] / (x1 - free.x0).max(f64::MIN_POSITIVE)).min(free.y1)
                };
                edges[k] = Edges {
                    x0: free.x0,
                    y0: y,
                    x1,
                    y1,
                };
                y = y1;
            }
            free.x0 = x1;
        } else {
            // A row on top of the free space.
            let y1 = if last || fw <= 0.0 {
                free.y1
            } else {
                (free.y0 + sum / fw).min(free.y1)
            };
            let mut x = free.x0;
            for k in i..j {
                let x1 = if k + 1 == j {
                    free.x1
                } else {
                    (x + areas[k] / (y1 - free.y0).max(f64::MIN_POSITIVE)).min(free.x1)
                };
                edges[k] = Edges {
                    x0: x,
                    y0: free.y0,
                    x1,
                    y1,
                };
                x = x1;
            }
            free.y0 = y1;
        }
        i = j;
    }
    let cx = |v: f64| -> u16 { (v.round().clamp(0.0, w) as u16).min(area.width) };
    let cy = |v: f64| -> u16 {
        ((v / CELL_ASPECT).round().clamp(0.0, f64::from(area.height)) as u16).min(area.height)
    };
    for (k, &i) in order.iter().enumerate() {
        let e = edges[k];
        let (x0, x1, y0, y1) = (cx(e.x0), cx(e.x1), cy(e.y0), cy(e.y1));
        if x1 > x0 && y1 > y0 {
            out[i] = Rect::new(area.x + x0, area.y + y0, x1 - x0, y1 - y0);
        }
    }
    out
}

/// The blocks for `sizes` (biggest first, as `App::entries`) in `area`:
/// as many entries as get a readable block, the tail grouped into one
/// "+N smaller" block. Zero-byte entries are left out.
pub(super) fn plan(sizes: &[u64], area: Rect) -> Vec<(Tile, Rect)> {
    let cells = f64::from(area.width) * f64::from(area.height);
    let n = sizes.iter().take_while(|b| **b > 0).count();
    if n == 0 || cells < 1.0 {
        return Vec::new();
    }
    let total: f64 = sizes[..n].iter().map(|&b| b as f64).sum();
    let max_tiles = ((cells / MIN_CELLS) as usize).clamp(1, MAX_TILES);
    let mut k = sizes[..n]
        .iter()
        .take_while(|&&b| b as f64 / total * cells >= MIN_CELLS)
        .count()
        .clamp(1, max_tiles);
    if k < n && k == max_tiles {
        // Room for the "+N smaller" block.
        k = (k - 1).max(1);
    }
    if n - k == 1 {
        k = n;
    }
    let mut layout: Vec<u64> = sizes[..k].to_vec();
    let mut tiles: Vec<Tile> = (0..k).map(Tile::Entry).collect();
    if k < n {
        let bytes: u64 = sizes[k..n].iter().sum();
        // Big enough to see and click, even when the tail is tiny.
        let floor = (total * MIN_CELLS / cells).ceil() as u64;
        layout.push(bytes.max(floor).max(1));
        tiles.push(Tile::Rest {
            first: k,
            count: n - k,
            bytes,
        });
    }
    squarify(&layout, area)
        .into_iter()
        .zip(tiles)
        .filter(|(r, _)| r.width > 0 && r.height > 0)
        .map(|(r, t)| (t, r))
        .collect()
}

/// The kind of an entry, for its colour.
pub(super) fn kind_of(name: &str, is_dir: bool) -> Kind {
    if is_dir {
        return Kind::Folder;
    }
    let n = name.to_ascii_lowercase();
    if crate::catalog::never(&n) {
        return Kind::Data;
    }
    let ext = |list: &[&str]| list.iter().any(|e| n.ends_with(e));
    let archive = [
        ".tar", ".gz", ".tgz", ".zip", ".xz", ".zst", ".bz2", ".7z", ".rar", ".bak", ".dump",
        ".iso", ".img", ".backup", ".sql", ".old", ".deb", ".rpm",
    ];
    if ext(&[".log", ".journal", ".out", ".err"]) || n.contains(".log.") {
        Kind::Log
    } else if ext(&archive) {
        Kind::Archive
    } else if crate::cleanup::rotated_base(&n).is_some() {
        // syslog.1, messages-20261201
        Kind::Log
    } else if ext(&[
        ".jpg", ".jpeg", ".png", ".gif", ".webp", ".svg", ".mp4", ".mkv", ".avi", ".mov", ".webm",
        ".mp3", ".wav", ".flac", ".ogg", ".m4a", ".heic", ".pdf",
    ]) {
        Kind::Media
    } else if ext(&[
        ".rs", ".go", ".py", ".js", ".ts", ".json", ".yml", ".yaml", ".toml", ".md", ".txt",
        ".html", ".css", ".php", ".java", ".c", ".h", ".cpp", ".sh", ".conf", ".xml", ".csv",
        ".ini",
    ]) {
        Kind::Code
    } else {
        Kind::Other
    }
}

fn entry_kind(e: &Entry) -> Kind {
    kind_of(&e.name, e.is_dir)
}

/// The tile of the last frame that holds the cursor.
fn current(app: &App) -> Option<(usize, Tile, Rect)> {
    let sel = app.sel[BROWSE];
    app.map_tiles
        .borrow()
        .iter()
        .enumerate()
        .find(|(_, (t, _))| match *t {
            Tile::Entry(i) => i == sel,
            Tile::Rest { first, count, .. } => sel >= first && sel < first + count,
        })
        .map(|(k, (t, r))| (k, *t, *r))
}

/// The block next to `from` in a direction, by position on screen: the
/// nearest one beyond its edge, preferring one beside its centre.
fn neighbour(tiles: &[(Tile, Rect)], from: Rect, code: KeyCode) -> Option<usize> {
    let (cx, cy) = (
        i32::from(from.x) * 2 + i32::from(from.width),
        i32::from(from.y) * 2 + i32::from(from.height),
    );
    tiles
        .iter()
        .enumerate()
        .filter_map(|(k, (_, r))| {
            let (l, rt, t_, b) = (
                i32::from(r.x),
                i32::from(r.x + r.width),
                i32::from(r.y),
                i32::from(r.y + r.height),
            );
            let (fl, fr, ft, fb) = (
                i32::from(from.x),
                i32::from(from.x + from.width),
                i32::from(from.y),
                i32::from(from.y + from.height),
            );
            // (gap along the move, distance across it)
            let (gap, across) = match code {
                KeyCode::Right | KeyCode::Char('l') if l >= fr => (l - fr, span_dist(cy, t_, b)),
                KeyCode::Left | KeyCode::Char('h') if rt <= fl => (fl - rt, span_dist(cy, t_, b)),
                KeyCode::Down | KeyCode::Char('j') if t_ >= fb => (t_ - fb, span_dist(cx, l, rt)),
                KeyCode::Up | KeyCode::Char('k') if b <= ft => (ft - b, span_dist(cx, l, rt)),
                _ => return None,
            };
            Some((k, gap * 4 + across))
        })
        .min_by_key(|&(k, score)| (score, k))
        .map(|(k, _)| k)
}

/// How far the doubled centre `c2` is from the span [a, b) (0 inside).
fn span_dist(c2: i32, a: i32, b: i32) -> i32 {
    if c2 < a * 2 {
        a * 2 - c2
    } else if c2 >= b * 2 {
        c2 - b * 2 + 1
    } else {
        0
    }
}

fn select_tile(app: &mut App, tile: Tile) {
    app.sel[BROWSE] = match tile {
        Tile::Entry(i) => i,
        Tile::Rest { first, .. } => first,
    };
}

/// Open a block: a folder is entered, a file shows its details, the
/// "+N smaller" block goes to the list of view 1 at its first item.
pub(super) fn open_tile(app: &mut App, tile: Tile) {
    select_tile(app, tile);
    match tile {
        Tile::Entry(i) => {
            let Some(e) = app.entries.get(i).cloned() else {
                return;
            };
            if e.is_dir {
                app.enter_dir(&e.path.to_string_lossy());
            } else {
                app.overlay = Overlay::Info(e);
            }
        }
        Tile::Rest { count, .. } => {
            app.tab = BROWSE;
            app.message = format!("The {count} smaller items, in the list of 1 Disk usage.");
        }
    }
}

/// Keys of the Disk map. Returns true when the key was the map's.
pub(super) fn key(app: &mut App, code: KeyCode) -> bool {
    match code {
        KeyCode::Right
        | KeyCode::Left
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Char('h' | 'j' | 'k' | 'l') => {
            let cur = current(app);
            let next = {
                let tiles = app.map_tiles.borrow();
                match cur {
                    Some((_, _, r)) => neighbour(&tiles, r, code).map(|k| tiles[k].0),
                    None => tiles.first().map(|t| t.0),
                }
            };
            match next {
                Some(t) => select_tile(app, t),
                None if app.map_tiles.borrow().is_empty() => {
                    // Not drawn yet: move along the list.
                    let n = app.entries.len();
                    app.sel[BROWSE] = if matches!(
                        code,
                        KeyCode::Right | KeyCode::Down | KeyCode::Char('l' | 'j')
                    ) {
                        (app.sel[BROWSE] + 1).min(n.saturating_sub(1))
                    } else {
                        app.sel[BROWSE].saturating_sub(1)
                    };
                }
                None => {}
            }
        }
        KeyCode::Home | KeyCode::PageUp => app.sel[BROWSE] = 0,
        KeyCode::End | KeyCode::PageDown => {
            let last = app.map_tiles.borrow().last().map(|t| t.0);
            if let Some(t) = last {
                select_tile(app, t);
            }
        }
        KeyCode::Enter => match current(app) {
            Some((_, t, _)) => open_tile(app, t),
            None => {
                if let Some(i) = (app.sel[BROWSE] < app.entries.len()).then_some(app.sel[BROWSE]) {
                    open_tile(app, Tile::Entry(i));
                }
            }
        },
        KeyCode::Esc | KeyCode::Backspace => app.go_up(),
        _ => return false,
    }
    true
}

/// The folders of the breadcrumb: (label, path), from the scanned root.
pub(super) fn crumbs(root: &str, cwd: &str) -> Vec<(String, String)> {
    let mut v = vec![(root.to_string(), root.to_string())];
    let base = root.trim_end_matches('/');
    let rel = cwd.strip_prefix(base).unwrap_or("");
    let mut path = base.to_string();
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        path = format!("{path}/{part}");
        v.push((part.to_string(), path.clone()));
    }
    v
}

fn draw_crumbs(f: &mut Frame, app: &App, area: Rect) {
    let all = crumbs(&app.root, &app.cwd);
    let sep = " › ";
    let w = |s: &str| widgets::width(s) as u16;
    // Drop folders from the left until the path fits.
    let lead = " ";
    let mut from = 0;
    loop {
        let need: u16 = w(lead)
            + if from > 0 { w("… › ") } else { 0 }
            + all[from..]
                .iter()
                .map(|(l, _)| w(&widgets::printable(l)) + w(sep))
                .sum::<u16>();
        if need <= area.width || from + 1 >= all.len() {
            break;
        }
        from += 1;
    }
    let mut spans = vec![Span::raw(lead)];
    let mut x = area.x + w(lead);
    if from > 0 {
        spans.push(Span::styled("… › ", t().muted()));
        x += w("… › ");
    }
    let last = all.len() - 1;
    for (i, (label, path)) in all.iter().enumerate().skip(from) {
        let label = widgets::trunc_end(
            &widgets::printable(label),
            usize::from(area.width.saturating_sub(x - area.x)),
        );
        let lw = w(&label);
        let style = if i == last {
            t().strong()
        } else {
            t().accent().add_modifier(Modifier::UNDERLINED)
        };
        spans.push(Span::styled(label, style));
        if i != last && x + lw <= area.x + area.width {
            app.hits
                .borrow_mut()
                .push((Rect::new(x, area.y, lw.max(1), 1), Hit::Crumb(path.clone())));
        }
        x += lw;
        if i != last {
            spans.push(Span::styled(sep, t().muted()));
            x += w(sep);
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The legend: the kinds on the map now, in their colours.
fn legend(kinds: &[Kind], width: u16) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1;
    for k in kinds {
        let label = format!("■ {} ", k.label());
        let lw = widgets::width(&label);
        if used + lw + 2 > usize::from(width) {
            break;
        }
        used += lw;
        spans.push(Span::styled("■", t().kind(*k)));
        spans.push(Span::styled(format!(" {} ", k.label()), t().muted()));
    }
    Line::from(spans)
}

/// One block: boxed when it has room, otherwise filled with its colour.
#[allow(clippy::too_many_arguments)]
fn draw_tile(
    f: &mut Frame,
    r: Rect,
    kind: Kind,
    name: &str,
    bytes: u64,
    pct: f64,
    selected: bool,
    picked: bool,
) {
    let name = format!(
        "{}{}",
        if picked { "[x] " } else { "" },
        widgets::printable(name)
    );
    let share = format!("{pct:.1}%");
    if r.width >= 5 && r.height >= 3 {
        let border = if selected {
            t().selected()
        } else {
            t().kind(kind)
        };
        let b = Block::bordered()
            .border_type(if selected {
                BorderType::Thick
            } else {
                BorderType::Plain
            })
            .border_style(border)
            .style(t().panel());
        let inner = b.inner(r);
        f.render_widget(b, r);
        let iw = usize::from(inner.width);
        let size = fit_size(bytes, iw);
        let mut lines = vec![Line::styled(
            widgets::trunc_end(&name, iw),
            t().kind(kind).add_modifier(Modifier::BOLD),
        )];
        if inner.height >= 3 {
            lines.push(Line::styled(size, t().text()));
            if widgets::width(&share) <= iw {
                lines.push(Line::styled(share, t().muted()));
            }
        } else if inner.height == 2 {
            let both = format!("{size} {share}");
            let l = if widgets::width(&both) <= iw {
                both
            } else {
                size
            };
            lines.push(Line::styled(l, t().text()));
        }
        f.render_widget(Paragraph::new(lines), inner);
    } else {
        let style = if selected {
            t().selected()
        } else {
            t().kind_fill(kind)
        };
        // A label only where it reads: no stumps of names.
        let w = usize::from(r.width);
        let mut lines = Vec::new();
        if w >= 6 {
            lines.push(Line::from(widgets::trunc_end(&name, w)));
            if r.height >= 2 {
                lines.push(Line::from(fit_size(bytes, w)));
            }
        }
        f.render_widget(Paragraph::new(lines).style(style), r);
    }
}

/// A size that fits `w` columns: "841.17 MiB", else "841M", else nothing.
fn fit_size(bytes: u64, w: usize) -> String {
    let full = human(bytes as i64);
    if widgets::width(&full) <= w {
        return full;
    }
    const UNITS: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    let short = if v < 10.0 && u > 0 {
        format!("{v:.1}{}", UNITS[u])
    } else {
        format!("{v:.0}{}", UNITS[u])
    };
    if widgets::width(&short) <= w {
        short
    } else {
        String::new()
    }
}

/// One row of the breakdown under the map: (name, bytes, is a folder).
type Part = (String, u64, bool);

/// What a folder holds, from the scan tree: its folders, its biggest files
/// and the rest of its files as one row; biggest first.
fn parts_of(app: &App, path: &str) -> Option<Vec<Part>> {
    let n = app.node(path)?;
    let mut v: Vec<Part> = n
        .children
        .iter()
        .map(|c| (c.name.to_string(), c.total_bytes, true))
        .collect();
    let mut listed = 0u64;
    for fe in &n.top_files {
        listed += fe.bytes;
        v.push((fe.name.to_string(), fe.bytes, false));
    }
    let rest = n.own_bytes.saturating_sub(listed);
    if rest > 0 {
        v.push(("(other files here)".into(), rest, false));
    }
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Some(v)
}

/// The breakdown box: what the hovered or selected block holds.
fn draw_breakdown(f: &mut Frame, app: &App, area: Rect, tile: Option<Tile>, folder_total: u64) {
    let cols = [
        col("size", 11).r(),
        col("share", 18).p(3),
        col("name", 20).flex(),
    ];
    let list = |f: &mut Frame, title: &str, right: &str, rows: &[Part], whole: u64| {
        let biggest = rows.iter().map(|r| r.1).max().unwrap_or(1).max(1);
        super::render_list(
            f,
            app,
            area,
            panel(title, right, area.width, false),
            ListView {
                list: None,
                cols: &cols,
                n: rows.len(),
                sel: 0,
                empty: "Nothing inside (or not scanned yet).",
            },
            |i| {
                let (name, b, dir) = &rows[i];
                (
                    vec![
                        tx(human(*b as i64)),
                        Cx::Bar {
                            pct: super::pct_of(*b, whole),
                            fill: *b as f64 / biggest as f64,
                            style: t().kind(kind_of(name, *dir)),
                        },
                        tx(format!("{name}{}", if *dir { "/" } else { "" })),
                    ],
                    if *dir { t().strong() } else { t().text() },
                )
            },
        );
    };
    match tile {
        Some(Tile::Entry(i)) => {
            let Some(e) = app.entries.get(i) else { return };
            let path = e.path.to_string_lossy().into_owned();
            if e.is_dir {
                let rows = parts_of(app, &path).unwrap_or_default();
                let right = format!("{} · {} items", human(e.bytes as i64), rows.len());
                list(f, &format!("Inside {}/", e.name), &right, &rows, e.bytes);
            } else {
                let now = crate::util::now_secs();
                super::detail_panel(
                    f,
                    area,
                    &e.name,
                    vec![
                        widgets::kv("path", path.clone()),
                        widgets::kv(
                            "size",
                            format!(
                                "{} · {:.1}% of this folder",
                                human(e.bytes as i64),
                                super::pct_of(e.bytes, folder_total)
                            ),
                        ),
                        widgets::kv("kind", entry_kind(e).label()),
                        widgets::kv(
                            "changed",
                            format!("{} ago", crate::insight::age_text(e.mtime, now)),
                        ),
                        widgets::kv(
                            "never-touch",
                            if crate::protect::covered(&app.protected, &path) {
                                "yes"
                            } else {
                                "no"
                            },
                        ),
                    ],
                );
            }
        }
        Some(Tile::Rest {
            first,
            count,
            bytes,
        }) => {
            let rows: Vec<Part> = app
                .entries
                .iter()
                .skip(first)
                .take(count)
                .map(|e| (e.name.clone(), e.bytes, e.is_dir))
                .collect();
            let right = format!("{} · {count} items", human(bytes as i64));
            list(
                f,
                &format!("{count} smaller items"),
                &right,
                &rows,
                folder_total,
            );
        }
        None => super::note_panel(
            f,
            area,
            "Breakdown",
            "Move to a block (arrows, or the mouse) to see what it holds.".into(),
        ),
    }
}

/// View 2: breadcrumb, the map with its legend, the breakdown under it.
pub(super) fn draw(f: &mut Frame, app: &App, body: Rect) {
    app.page.set(1);
    app.map_tiles.borrow_mut().clear();
    let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).split(body);
    draw_crumbs(f, app, parts[0]);
    let rest = parts[1];
    let (map_area, under) = if rest.height >= 16 {
        let h = (rest.height * 2 / 5).clamp(6, 14);
        let p = Layout::vertical([Constraint::Min(8), Constraint::Length(h)]).split(rest);
        (p[0], Some(p[1]))
    } else {
        (rest, None)
    };
    let sizes: Vec<u64> = app.entries.iter().map(|e| e.bytes).collect();
    let total: u64 = sizes.iter().sum();
    let (np, pb) = app.disk_picked();
    let title = if np > 0 {
        format!("Disk map · {np} picked · {}", human(pb as i64))
    } else {
        "Disk map".to_string()
    };
    // The blocks are laid out first, to say in the title how many.
    let probe = Block::bordered();
    let inner = probe.inner(map_area);
    let tiles = plan(&sizes, inner);
    let shown = tiles
        .iter()
        .filter(|(t, _)| matches!(t, Tile::Entry(_)))
        .count();
    let smaller = tiles.iter().find_map(|(t, _)| match t {
        Tile::Rest { count, .. } => Some(*count),
        _ => None,
    });
    let right = format!(
        "{} · {} items · {shown} blocks{}",
        human(total as i64),
        app.entries.len(),
        smaller
            .map(|c| format!(" · +{c} smaller"))
            .unwrap_or_default()
    );
    let mut kinds: Vec<Kind> = tiles
        .iter()
        .map(|(t, _)| match t {
            Tile::Entry(i) => entry_kind(&app.entries[*i]),
            Tile::Rest { .. } => Kind::Rest,
        })
        .collect();
    kinds.sort();
    kinds.dedup();
    let block =
        panel(&title, &right, map_area.width, true).title_bottom(legend(&kinds, map_area.width));
    f.render_widget(block, map_area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    // A click on the map outside every block (its frame) goes up.
    app.hits.borrow_mut().push((map_area, Hit::MapOut));
    let sel = app.sel[BROWSE];
    let mut hover = None;
    for (k, (tile, r)) in tiles.iter().enumerate() {
        let (kind, name, bytes, selected, picked) = match *tile {
            Tile::Entry(i) => {
                let e = &app.entries[i];
                (
                    entry_kind(e),
                    format!("{}{}", e.name, if e.is_dir { "/" } else { "" }),
                    e.bytes,
                    i == sel,
                    app.disk_picks.contains_key(&e.path),
                )
            }
            Tile::Rest {
                first,
                count,
                bytes,
            } => (
                Kind::Rest,
                format!("+{count} smaller"),
                bytes,
                sel >= first && sel < first + count,
                false,
            ),
        };
        if selected {
            hover = Some(*tile);
        }
        draw_tile(
            f,
            *r,
            kind,
            &name,
            bytes,
            super::pct_of(bytes, total),
            selected,
            picked,
        );
        app.hits.borrow_mut().push((*r, Hit::MapTile(k)));
    }
    if tiles.is_empty() {
        let msg = if app.entries.is_empty() {
            "This folder is empty (or cannot be read)."
        } else {
            "Everything here is 0 bytes (or sizes come with the scan)."
        };
        f.render_widget(
            Paragraph::new(Span::styled(format!(" {msg}"), t().muted())),
            Rect { height: 1, ..inner },
        );
    }
    *app.map_tiles.borrow_mut() = tiles;
    if let Some(u) = under {
        draw_breakdown(f, app, u, hover, total);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlaps(a: Rect, b: Rect) -> bool {
        a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
    }

    fn check(sizes: &[u64], area: Rect) {
        let rects = squarify(sizes, area);
        assert_eq!(rects.len(), sizes.len());
        let total: u64 = sizes.iter().sum();
        let mut cells = 0u32;
        for (i, r) in rects.iter().enumerate() {
            if sizes[i] == 0 {
                assert_eq!(r.area(), 0, "zero sizes get nothing");
            }
            if r.area() == 0 {
                continue;
            }
            cells += r.area();
            assert!(
                r.x >= area.x
                    && r.y >= area.y
                    && r.x + r.width <= area.x + area.width
                    && r.y + r.height <= area.y + area.height,
                "{r:?} leaves {area:?}"
            );
            for (j, q) in rects.iter().enumerate().skip(i + 1) {
                assert!(
                    q.area() == 0 || !overlaps(*r, *q),
                    "{i} {r:?} overlaps {j} {q:?}"
                );
            }
            // Proportional, up to half a cell on each edge.
            let want = sizes[i] as f64 / total as f64 * f64::from(area.area());
            let slack = f64::from(r.width + r.height) + 2.0;
            assert!(
                (f64::from(r.area()) - want).abs() <= slack,
                "{i}: {} cells for {want:.1} ({r:?} in {area:?})",
                r.area()
            );
        }
        if total > 0 {
            assert_eq!(cells, area.area(), "the blocks tile the whole area");
        }
    }

    #[test]
    fn squarify_is_proportional_inside_and_never_overlaps() {
        let areas = [
            Rect::new(0, 0, 20, 5),
            Rect::new(3, 2, 80, 24),
            Rect::new(0, 0, 120, 40),
            Rect::new(10, 1, 300, 100),
            Rect::new(0, 0, 1, 1),
            Rect::new(0, 0, 0, 7),
        ];
        let sets: Vec<Vec<u64>> = vec![
            vec![],
            vec![0],
            vec![0, 0, 0],
            vec![1],
            vec![500, 300, 100, 50, 25, 25],
            vec![1, 1, 1, 1],
            vec![u64::MAX / 4, 1, 0, 7],
            (1..=1000).map(|i| i * 37 % 1013 + 1).collect(),
            (0..1000)
                .map(|i| if i % 3 == 0 { 0 } else { 1 << (i % 30) })
                .collect(),
        ];
        for a in areas {
            for s in &sets {
                if s.len() < 50 || a.area() >= 2000 {
                    check(s, a);
                } else {
                    // Many tiny blocks: still inside and disjoint.
                    let r = squarify(s, a);
                    assert_eq!(r.len(), s.len());
                    for x in r.iter().filter(|r| r.area() > 0) {
                        assert!(x.x + x.width <= a.x + a.width && x.y + x.height <= a.y + a.height);
                    }
                }
            }
        }
        // Squarified: a few big equal blocks come out close to square
        // (in cells two wide per one tall).
        let r = squarify(&[1, 1, 1, 1], Rect::new(0, 0, 80, 40));
        for x in r {
            let ratio = f64::from(x.width) / (f64::from(x.height) * 2.0);
            assert!((0.5..=2.0).contains(&ratio), "{x:?}");
        }
    }

    #[test]
    fn plan_groups_the_tail_and_never_panics() {
        for (w, h) in [
            (20u16, 5u16),
            (60, 10),
            (80, 24),
            (200, 55),
            (300, 100),
            (1, 1),
        ] {
            let area = Rect::new(1, 1, w, h);
            for n in [0usize, 1, 2, 1000] {
                let mut sizes: Vec<u64> = (0..n).map(|i| (n - i) as u64 * 1000).collect();
                if n > 3 {
                    sizes[n - 1] = 0;
                    sizes[n - 2] = 0;
                }
                let tiles = plan(&sizes, area);
                assert!(tiles.len() <= MAX_TILES);
                let rests = tiles
                    .iter()
                    .filter(|(t, _)| matches!(t, Tile::Rest { .. }))
                    .count();
                assert!(rests <= 1);
                if n == 1000 {
                    assert!(rests == 1, "{w}x{h}: the tail is one block");
                    let shown = tiles.len() - 1;
                    match tiles.iter().find(|(t, _)| matches!(t, Tile::Rest { .. })) {
                        Some((Tile::Rest { first, count, .. }, _)) => {
                            assert!(*first >= shown, "{first} {shown}");
                            assert_eq!(first + count, n - 2, "zero-byte entries left out");
                        }
                        _ => unreachable!(),
                    }
                }
                for (_, r) in &tiles {
                    assert!(r.x >= area.x && r.x + r.width <= area.x + area.width);
                }
            }
        }
        // Small terminals show fewer, bigger blocks.
        let sizes: Vec<u64> = (1..=200).rev().collect();
        let small = plan(&sizes, Rect::new(0, 0, 40, 8)).len();
        let big = plan(&sizes, Rect::new(0, 0, 200, 50)).len();
        assert!(small < big, "{small} < {big}");
        assert!(plan(&[0, 0], Rect::new(0, 0, 50, 20)).is_empty());
    }

    #[test]
    fn kinds_neighbours_and_crumbs() {
        assert_eq!(kind_of("var", true), Kind::Folder);
        assert_eq!(kind_of("syslog.1", false), Kind::Log);
        assert_eq!(kind_of("app.log", false), Kind::Log);
        assert_eq!(kind_of("backup.tar.gz", false), Kind::Archive);
        assert_eq!(kind_of("shop.sqlite", false), Kind::Data);
        assert_eq!(kind_of("a.PNG", false), Kind::Media);
        assert_eq!(kind_of("main.rs", false), Kind::Code);
        assert_eq!(kind_of("vmlinuz", false), Kind::Other);
        assert_eq!(fit_size(841 << 20, 20), human(841 << 20));
        assert_eq!(fit_size(841 << 20, 5), "841M");
        assert_eq!(fit_size(2200 << 20, 4), "2.1G");
        assert_eq!(fit_size(5, 4), "5 B");
        assert_eq!(fit_size(5, 2), "5B");
        assert_eq!(fit_size(841 << 20, 2), "");
        // Two blocks side by side, one under the first.
        let tiles = vec![
            (Tile::Entry(0), Rect::new(0, 0, 10, 5)),
            (Tile::Entry(1), Rect::new(10, 0, 10, 9)),
            (Tile::Entry(2), Rect::new(0, 5, 10, 5)),
        ];
        let r = |k: KeyCode, from: usize| neighbour(&tiles, tiles[from].1, k);
        assert_eq!(r(KeyCode::Right, 0), Some(1));
        assert_eq!(r(KeyCode::Char('l'), 2), Some(1));
        assert_eq!(r(KeyCode::Down, 0), Some(2));
        assert_eq!(r(KeyCode::Char('k'), 2), Some(0));
        assert_eq!(r(KeyCode::Left, 1), Some(0), "the one beside the centre");
        assert_eq!(r(KeyCode::Up, 0), None);
        assert_eq!(r(KeyCode::Enter, 0), None);
        let c = crumbs("/", "/var/log/nginx");
        assert_eq!(
            c.iter().map(|x| x.1.as_str()).collect::<Vec<_>>(),
            vec!["/", "/var", "/var/log", "/var/log/nginx"]
        );
        let c = crumbs("/srv", "/srv/a");
        assert_eq!(c[1], ("a".to_string(), "/srv/a".to_string()));
        assert_eq!(crumbs("/srv", "/srv").len(), 1);
    }
}
