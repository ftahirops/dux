//! `dux` / `dux ui`: the terminal UI (spec UI-1..6, A11).
//!
//! Five views, chosen with 1-5, Tab or a click on the top bar:
//! 1 Disk usage: folder browser, biggest first, a disk selector on top
//!   (d); read-only: nothing here changes a file.
//! 2 Activity: disk I/O now and who is writing.
//! 3 Usage by group: an Overview of every group's size, then Docker,
//!   Projects, Services and Logs in detail (o d p s l).
//! 4 Cleanup: everything that can be cleaned, summed per group; pick and
//!   apply with a confirmation (RISKY ones typed).
//! 5 History: every action dux took.
//!
//! A key bar (letters with names, clickable) sits at the bottom. No F-keys:
//! terminals and multiplexers take many of them (spec UI-2). Lists fit one
//! screen and page with PgUp/PgDn (or the mouse wheel); never-touch can be
//! added and removed (n) wherever a path is shown.
//!
//! Layout (spec UI-5, UI-8): a header bar (host, version, scan age, disk
//! gauges), the tab bar, the body made of rounded panels, a status line and
//! the key bar. A dark theme is painted over the whole frame (`theme`);
//! layouts follow breakpoints (`layout`); panels, fitted tables and modal
//! boxes are shared (`widgets`). When a disk is 90 % full a "Free space
//! now" banner offers F: Cleanup with every SAFE item picked.

use crate::cleanup::{Action, Item};
use crate::fix::Safety;
use crate::gather::{self, Gathered};
use crate::util::human;
use crate::walker::DirNode;
use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    prelude::*,
    widgets::{Block, Padding, Paragraph, Row, Table, TableState, Wrap},
};
use std::cell::{Cell, RefCell};
use std::io::stdout;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod layout;
mod theme;
pub(crate) mod views;
mod widgets;

use layout::Class;
use theme::t;
use widgets::{
    cell_line, col, fit_cols, framed, kv, layout_keys, modal, panel, trunc_end, tx, Col, Cx, Hit,
    KeyItem, List,
};

/// The five views (spec UI-1).
const VIEWS: [&str; 5] = [
    "1 Disk usage",
    "2 Activity",
    "3 Usage by group",
    "4 Cleanup",
    "5 History",
];
/// The same, short, for narrow terminals.
const VIEWS_SHORT: [&str; 5] = ["1 Disk", "2 Activity", "3 Groups", "4 Cleanup", "5 History"];
/// The screens of view 3, in order, with the letter that opens each.
const GROUPS: [(usize, &str, char); 5] = [
    (OVERVIEW, "Overview", 'o'),
    (DOCKER, "Docker", 'd'),
    (PROJECTS, "Projects", 'p'),
    (SERVICES, "Services", 's'),
    (LOGS, "Logs", 'l'),
];
const BROWSE: usize = 0;
const DISKS: usize = 1;
const ACTIVITY: usize = 2;
const DOCKER: usize = 3;
const LOGS: usize = 4;
const PROJECTS: usize = 5;
const FIXES: usize = 6;
const HISTORY: usize = 7;
const SERVICES: usize = 8;
const OVERVIEW: usize = 9;
const SCREENS: usize = 10;

/// Which of the five views a screen belongs to.
/// The Activity refresh interval: [ui] refresh in dux.toml (default 5 s).
fn ui_refresh() -> Duration {
    crate::notify::NotifyConfig::load(std::path::Path::new(crate::config::DEFAULT_FILE))
        .ok()
        .and_then(|c| c.raw.get("DUX_UI_REFRESH").cloned())
        .and_then(|v| crate::util::parse_duration(&v).ok())
        .map(|s| Duration::from_secs((s as u64).clamp(1, 60)))
        .unwrap_or(Duration::from_secs(5))
}

fn view_of(screen: usize) -> usize {
    match screen {
        BROWSE | DISKS => 0,
        ACTIVITY => 1,
        DOCKER | LOGS | PROJECTS | SERVICES | OVERVIEW => 2,
        FIXES => 3,
        _ => 4,
    }
}

#[derive(Clone, Debug)]
struct Entry {
    /// Display name (lossy for names that are not UTF-8).
    name: String,
    /// The exact path on disk: every action uses this, never the display name.
    path: std::path::PathBuf,
    is_dir: bool,
    bytes: u64,
    items: u64,
    mtime: i64,
    uid: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mark {
    Keep,
    Remove,
    Never,
}

/// Each confirmation holds exactly what it will act on, captured when it
/// opened, so a scan finishing (which re-sorts lists) cannot change it.
#[derive(Debug)]
enum Overlay {
    None,
    ApplyFixes {
        items: Vec<Item>,
        bytes: u64,
        risky: bool,
        /// The full warning of each RISKY item, shown before D is accepted.
        cautions: Vec<String>,
    },
    ApplyProject {
        items: Vec<Item>,
        bytes: u64,
    },
    /// Taking a path off the never-touch list: asks first.
    Unprotect(String),
    Info(Entry),
    Help,
}

struct App {
    root: String,
    tab: usize,
    data: Gathered,
    loading: bool,
    progress: Arc<AtomicU64>,
    rx: Option<Receiver<Gathered>>,
    sel: [usize; SCREENS],
    /// The group screen view 3 shows.
    group: usize,
    cwd: String,
    entries: Vec<Entry>,
    picked: Vec<bool>,
    project_open: Option<usize>,
    project_marks: Vec<Mark>,
    project_sel: usize,
    sampler: crate::live::Sampler,
    live: crate::live::Live,
    last_sample: Option<Instant>,
    changes: Vec<crate::walker::Change>,
    changes_at: Option<i64>,
    protected: Vec<String>,
    overlay: Overlay,
    message: String,
    /// State of the organised views (Docker, Logs, Projects, History) and
    /// the running action job.
    v: views::State,
    /// Cleanup categories opened with Enter (spec A6.25).
    open_cats: std::collections::HashSet<&'static str>,
    /// Activity refresh interval and freeze (f).
    every: Duration,
    frozen: bool,
    samples: u32,
    /// Docker report fetched apart from the walk, so its view is ready fast.
    rx_docker: Option<Receiver<Option<crate::docker::Report>>>,
    /// A manual rescan (this folder, or the whole filesystem) is running.
    rescan_rx: Option<Receiver<anyhow::Result<String>>>,
    /// The data shown is the sentinel's snapshot from this time, until the
    /// fresh walk finishes.
    snapshot_at: Option<i64>,
    /// Views show the cached results of the scan made at this time.
    cached_at: Option<i64>,
    /// Rows that fit on one page of the current list (set while drawing).
    page: Cell<usize>,
    /// Everything clickable on the last frame, recorded while drawing.
    hits: RefCell<Vec<(Rect, Hit)>>,
    /// The breakpoint of the last frame.
    cls: Cell<Class>,
    /// This machine's name, for the header.
    host: String,
    /// Read-only cleaner explanation sub-view inside Cleanup (T33).
    cleaners_open: bool,
    cleaners_sel: usize,
    cleaners: Vec<crate::cleaners::preview::InstancePlan>,
    rx_cleaners: Option<Receiver<Vec<crate::cleaners::preview::InstancePlan>>>,
}

impl App {
    fn new(root: &str) -> App {
        App {
            root: root.to_string(),
            tab: BROWSE,
            data: Gathered::default(),
            loading: true,
            progress: Arc::new(AtomicU64::new(0)),
            rx: None,
            sel: [0; SCREENS],
            group: OVERVIEW,
            cwd: root.to_string(),
            entries: Vec::new(),
            picked: Vec::new(),
            project_open: None,
            project_marks: Vec::new(),
            project_sel: 0,
            sampler: crate::live::Sampler::default(),
            live: crate::live::Live::default(),
            last_sample: None,
            changes: Vec::new(),
            changes_at: None,
            protected: crate::protect::load(),
            overlay: Overlay::None,
            message: String::new(),
            v: views::State::default(),
            open_cats: Default::default(),
            every: ui_refresh(),
            frozen: false,
            samples: 0,
            rx_docker: None,
            rescan_rx: None,
            snapshot_at: None,
            cached_at: None,
            page: Cell::new(20),
            hits: RefCell::new(Vec::new()),
            cls: Cell::new(Class::Medium),
            host: std::fs::read_to_string("/proc/sys/kernel/hostname")
                .map(|h| h.trim().to_string())
                .unwrap_or_default(),
            cleaners_open: false,
            cleaners_sel: 0,
            cleaners: Vec::new(),
            rx_cleaners: None,
        }
    }

    fn open_cleaners_view(&mut self) {
        self.cleaners_open = true;
        self.cleaners_sel = 0;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let snap = crate::cleaners::registry::collect_snapshot();
            let _ = tx.send(snap.plans);
        });
        self.rx_cleaners = Some(rx);
    }

    fn reload(&mut self) {
        self.reload_opts(false)
    }

    /// Start a scan: from the sentinel's snapshot when it is young, or a
    /// walk now when `fresh` (R, after a cleanup).
    fn reload_opts(&mut self, fresh: bool) {
        let (tx, rx) = channel();
        let root = self.root.clone();
        let p = self.progress.clone();
        p.store(0, Ordering::Relaxed);
        std::thread::spawn(move || {
            let g = if fresh {
                gather::gather_fresh(&root, 4, Some(p))
            } else {
                gather::gather(&root, 4, Some(p))
            };
            let _ = tx.send(g);
        });
        self.rx = Some(rx);
        self.loading = true;
        self.data.disks = gather::disks();
        // Instant start: the sentinel's last snapshot of this disk shows
        // folder sizes at once, until the fresh walk replaces it.
        // Every view from the last scan at once (read-only until fresh).
        if self.data.tree.is_none() && self.data.logs.is_empty() && self.data.fixes.is_empty() {
            if let Some(c) = gather::load_cache(&self.root) {
                self.cached_at = Some(c.at);
                self.picked = vec![false; c.fixes.len()];
                self.data = Gathered {
                    disks: std::mem::take(&mut self.data.disks),
                    ..c
                };
            }
        }
        if self.data.tree.is_none() {
            if let Ok(Some(t)) = crate::snapshot::load(
                std::path::Path::new(crate::snapshot::DEFAULT_DIR),
                &self.root,
            ) {
                self.snapshot_at = Some(t.started_at);
                self.data.tree = Some(t);
            }
        }
        if self.data.docker.is_none() {
            let (dtx, drx) = channel();
            std::thread::spawn(move || {
                let _ = dtx.send(crate::docker::collect().ok());
            });
            self.rx_docker = Some(drx);
        }
        self.list_dir();
    }

    /// Rescan one folder (patch it into the snapshot) or, with `None`, the
    /// whole filesystem at the current root (rewrite its snapshot).
    fn start_rescan(&mut self, folder: Option<String>) {
        if self.rescan_rx.is_some() {
            self.message = "A rescan is already running.".into();
            return;
        }
        let dir = crate::sentinel::configured_snapshot_dir();
        let root = self.root.clone();
        let p = self.progress.clone();
        p.store(0, Ordering::Relaxed);
        self.message = match &folder {
            Some(f) => format!("Rescanning {f}..."),
            None => format!("Rescanning {root} (whole filesystem)..."),
        };
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let r = match folder {
                Some(f) => crate::rescan::rescan_folder_in(&root, &f, &dir).map(|o| match o {
                    Some((b, a)) => {
                        format!("Rescanned {f}: {} -> {}", human(b as i64), human(a as i64))
                    }
                    None => format!("{f}: nothing to patch; try R for a full rescan"),
                }),
                None => crate::rescan::rescan_all(&root, &dir, 4, Some(p))
                    .map(|(e, b)| format!("Rescanned {root}: {e} entries, {}", human(b as i64))),
            };
            let _ = tx.send(r);
        });
        self.rescan_rx = Some(rx);
        self.loading = true;
    }

    fn rescan_here(&mut self) {
        let cwd = self.cwd.clone();
        self.start_rescan(Some(cwd));
    }

    fn poll(&mut self) {
        if let Some(rx) = &self.rx_cleaners {
            if let Ok(plans) = rx.try_recv() {
                self.cleaners = plans;
                self.cleaners_sel = self.cleaners_sel.min(self.cleaners.len().saturating_sub(1));
                self.rx_cleaners = None;
            }
        }
        if let Some(rx) = &self.rescan_rx {
            if let Ok(r) = rx.try_recv() {
                self.rescan_rx = None;
                self.loading = false;
                match r {
                    Ok(m) => {
                        self.message = m;
                        self.reload();
                    }
                    Err(e) => self.message = format!("Rescan failed: {e:#}"),
                }
            }
        }
        if let Some(Ok(d)) = self.rx_docker.as_ref().map(|r| r.try_recv()) {
            if self.data.docker.is_none() {
                self.data.docker = d;
                self.clamp_all();
            }
            self.rx_docker = None;
        }
        let Some(rx) = &self.rx else { return };
        let Ok(mut g) = rx.try_recv() else { return };
        // Biggest first (spec UI-2).
        g.fixes.sort_by_key(|x| std::cmp::Reverse(x.frees));
        self.picked = vec![false; g.fixes.len()];
        self.changes.clear();
        self.changes_at = None;
        if let (Some(t), Ok(Some(prev))) = (
            g.tree.as_ref(),
            crate::snapshot::load(
                std::path::Path::new(crate::snapshot::DEFAULT_DIR),
                &self.root,
            ),
        ) {
            self.changes = crate::walker::diff(&prev.root, &t.root, 16 << 20);
            self.changes_at = Some(prev.started_at);
        }
        gather::save_cache(&self.root, &g);
        self.data = g;
        self.cached_at = None;
        self.loading = false;
        self.snapshot_at = None;
        self.rx = None;
        // The project list was replaced: marks made on the old one are void.
        if self.project_open.take().is_some() {
            self.project_marks.clear();
            self.message = "Scan finished; reopen the project to mark folders.".into();
        }
        // Follow the item the user moved to; an untouched cursor stays on top.
        let keep = (self.sel[BROWSE] > 0)
            .then(|| self.selected_entry().map(|e| e.name.clone()))
            .flatten();
        self.list_dir();
        if let Some(k) = keep {
            self.sel[BROWSE] = self.entries.iter().position(|e| e.name == k).unwrap_or(0);
        }
        self.clamp_all();
    }

    fn node(&self, path: &str) -> Option<&DirNode> {
        let t = self.data.tree.as_ref()?;
        let base = t.root_path.trim_end_matches('/');
        let rel = path.strip_prefix(base).unwrap_or(path);
        t.root.find(rel)
    }

    /// Folders get their sizes from the walk tree; files come from a live
    /// listing of this one directory.
    fn list_dir(&mut self) {
        let mut v = Vec::new();
        let node = self.node(&self.cwd);
        let by_name: std::collections::HashMap<&str, &DirNode> = node
            .map(|n| n.children.iter().map(|c| (c.name.as_str(), c)).collect())
            .unwrap_or_default();
        if let Ok(rd) = std::fs::read_dir(&self.cwd) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = e.path();
                let Ok(m) = path.symlink_metadata() else {
                    continue;
                };
                if m.is_dir() {
                    let child = by_name.get(name.as_str()).copied();
                    v.push(Entry {
                        name,
                        path,
                        is_dir: true,
                        bytes: child.map_or(0, |c| c.total_bytes),
                        items: child.map_or(0, |c| c.total_entries),
                        mtime: child.map_or(m.mtime(), |c| c.newest_change),
                        uid: m.uid(),
                    });
                } else {
                    v.push(Entry {
                        name,
                        path,
                        is_dir: false,
                        bytes: m.blocks() * 512,
                        items: 1,
                        mtime: m.mtime(),
                        uid: m.uid(),
                    });
                }
            }
        }
        // Biggest first, always (spec A11.4).
        v.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.name.cmp(&b.name)));
        self.entries = v;
    }

    fn selected_entry(&self) -> Option<&Entry> {
        self.entries.get(self.sel[BROWSE])
    }

    fn rows(&self) -> usize {
        self.rows_of(self.tab)
    }

    fn rows_of(&self, screen: usize) -> usize {
        match screen {
            BROWSE => self.entries.len(),
            DISKS => self.data.disks.len(),
            ACTIVITY => self.live.writing.len(),
            SERVICES => self.data.services.len(),
            DOCKER | LOGS | PROJECTS | HISTORY | OVERVIEW => views::rows(self, screen),
            _ => cleanup_rows(self).len(),
        }
    }

    /// Keep a screen's cursor on a row that exists: lists shrink when a
    /// scan, a cleanup or new Docker data replaces them.
    fn clamp_sel(&mut self, screen: usize) {
        let n = self.rows_of(screen);
        self.sel[screen] = self.sel[screen].min(n.saturating_sub(1));
        self.project_sel = self
            .project_sel
            .min(self.project_marks.len().saturating_sub(1));
        self.cleaners_sel = self.cleaners_sel.min(self.cleaners.len().saturating_sub(1));
    }

    fn clamp_all(&mut self) {
        for s in 0..SCREENS {
            self.clamp_sel(s);
        }
        views::clamp(self);
    }

    fn picked_total(&self) -> (usize, u64, bool) {
        let mut out = (0, 0, false);
        for (i, x) in self.data.fixes.iter().enumerate() {
            if self.picked.get(i).copied().unwrap_or(false) && !self.fix_protected(x) {
                out.0 += 1;
                out.1 += x.frees;
                out.2 |= x.safety == Safety::Risky;
            }
        }
        out
    }

    fn open_project(&mut self, i: usize) {
        let Some(p) = self.data.projects.get(i) else {
            return;
        };
        self.project_marks = p
            .artifact_dirs
            .iter()
            .map(|(d, _)| {
                if crate::protect::covered(&self.protected, d) {
                    Mark::Never
                } else {
                    Mark::Keep
                }
            })
            .collect();
        self.project_open = Some(i);
        self.project_sel = 0;
    }

    /// Is this fix's target on the never-touch list now?
    fn fix_protected(&self, x: &crate::fix::Suggestion) -> bool {
        crate::fix::target_path(x).is_some_and(|p| crate::protect::covered(&self.protected, &p))
    }

    /// Never-touch on/off for a path (spec A11.7): adds it, or asks before
    /// taking it off when it is on the list itself.
    fn toggle_never_touch(&mut self, path: &str) {
        let n = crate::protect::normalize(path);
        if self.protected.contains(&n) {
            self.overlay = Overlay::Unprotect(n);
        } else if crate::protect::covered(&self.protected, path) {
            self.message = format!(
                "{path} is inside a never-touch folder; remove that folder from the list instead"
            );
        } else {
            self.never_touch(path);
        }
    }

    fn unprotect(&mut self, path: &str) {
        match crate::protect::remove(path) {
            Ok(_) => {
                self.protected = crate::protect::load();
                self.message = format!("{path} is off the never-touch list");
            }
            Err(e) => self.message = format!("NOT changed: {e:#} (run as root)"),
        }
    }

    /// Returns true only when the path is really on the saved list.
    fn never_touch(&mut self, path: &str) -> bool {
        match crate::protect::add(path) {
            Ok(added) => {
                self.protected = crate::protect::load();
                self.message = if added {
                    format!("{path} is now on the never-touch list")
                } else {
                    format!("{path} was already on the never-touch list")
                };
                true
            }
            Err(e) => {
                self.message = format!("NOT protected: {e:#} (run as root)");
                false
            }
        }
    }

    fn is_root(&mut self) -> bool {
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        if !root {
            self.message = "Changing files needs root: run sudo dux".into();
        }
        root
    }

    /// Run the items in the background with a live progress window; each
    /// step and the measured space freed are logged to the History.
    fn apply_items(&mut self, items: Vec<Item>) {
        if !self.is_root() {
            return;
        }
        let title = if items.len() == 1 {
            "Applying 1 action".to_string()
        } else {
            format!("Applying {} actions", items.len())
        };
        let root = self.data.docker.as_ref().map(|d| d.root_dir.clone());
        self.v.job = Some(views::Job::start(title, items, root));
    }
}

// ---------------------------------------------------------------- lists ---

/// How a list is drawn: its columns, how many rows, which is selected and
/// what a click on it moves (`None`: a plain table, no cursor).
struct ListView<'a> {
    pub list: Option<List>,
    pub cols: &'a [Col],
    pub n: usize,
    pub sel: usize,
    pub empty: &'a str,
}

/// Draw a list in its panel: headings, one page of rows (the list turns
/// pages, spec A11.5), zebra rows, the selected row in the accent colour.
/// Records the page size and the rows' hit zone for the mouse.
fn render_list(
    f: &mut Frame,
    app: &App,
    area: Rect,
    block: Block<'static>,
    lv: ListView,
    row: impl Fn(usize) -> (Vec<Cx>, Style),
) {
    let mut inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    // One column of air between the border and the table.
    if inner.width > 20 && inner.x > area.x {
        inner.x += 1;
        inner.width -= 2;
    }
    let fitted = fit_cols(lv.cols, inner.width);
    let widths: Vec<Constraint> = fitted.iter().map(|&(_, w)| Constraint::Length(w)).collect();
    let header = Row::new(
        fitted
            .iter()
            .map(|&(i, w)| {
                let c = &lv.cols[i];
                let l = Line::from(trunc_end(c.head, usize::from(w)));
                if c.right {
                    l.alignment(Alignment::Right)
                } else {
                    l
                }
            })
            .collect::<Vec<_>>(),
    )
    .style(t().header());
    let page = usize::from(inner.height.saturating_sub(1)).max(1);
    let sel = lv.sel.min(lv.n.saturating_sub(1));
    let start = if lv.list.is_some() {
        app.page.set(page);
        sel - sel % page
    } else {
        0
    };
    let empty = Cx::T(String::new());
    let rows: Vec<Row> = (start..lv.n.min(start + page))
        .map(|i| {
            let (cells, style) = row(i);
            let style = if i % 2 == 1 {
                t().zebra().patch(style)
            } else {
                style
            };
            Row::new(
                fitted
                    .iter()
                    .map(|&(ci, w)| cell_line(cells.get(ci).unwrap_or(&empty), &lv.cols[ci], w))
                    .collect::<Vec<_>>(),
            )
            .style(style)
        })
        .collect();
    let mut state = TableState::default();
    if lv.list.is_some() && lv.n > 0 {
        state.select(Some(sel - start));
    }
    f.render_stateful_widget(
        Table::new(rows, widths)
            .header(header)
            .column_spacing(1)
            .row_highlight_style(t().selected()),
        inner,
        &mut state,
    );
    let data = Rect {
        y: inner.y + 1,
        height: inner.height.saturating_sub(1),
        ..inner
    };
    if lv.n == 0 && !lv.empty.is_empty() && data.height > 0 {
        f.render_widget(
            Paragraph::new(Span::styled(format!(" {}", lv.empty), t().muted())),
            Rect { height: 1, ..data },
        );
    }
    if let Some(list) = lv.list {
        app.hits.borrow_mut().push((
            data,
            Hit::Rows {
                list,
                offset: start,
                count: lv.n,
            },
        ));
    }
}

/// A detail panel: key/value lines, wrapped.
fn detail_panel(f: &mut Frame, area: Rect, title: &str, lines: Vec<Line<'static>>) {
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(panel(title, "", area.width, false).padding(Padding::horizontal(1))),
        area,
    );
}

/// A panel holding a short message.
fn note_panel(f: &mut Frame, area: Rect, title: &str, text: String) {
    f.render_widget(
        Paragraph::new(text)
            .style(t().text())
            .wrap(Wrap { trim: true })
            .block(panel(title, "", area.width, false).padding(Padding::horizontal(1))),
        area,
    );
}

fn short_count(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=999_999 => format!("{}k", n / 1000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn pct_of(part: u64, whole: u64) -> f64 {
    part as f64 * 100.0 / whole.max(1) as f64
}

// ---------------------------------------------------------------- frame ---

fn draw(f: &mut Frame, app: &mut App) {
    app.hits.borrow_mut().clear();
    let area = f.area();
    f.render_widget(Block::new().style(t().base()), area);
    if layout::too_small(area) {
        draw_too_small(f, area);
        return;
    }
    let cls = layout::class(area.width);
    app.cls.set(cls);
    app.clamp_sel(app.tab);
    let keys = keybar(app);
    let klines = layout_keys(&keys, area.width, if area.height >= 20 { 2 } else { 1 });
    let view = view_of(app.tab);
    let groups_h = u16::from(view == 2 && !app.cleaners_open);
    let ch = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(groups_h),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(klines.len() as u16),
    ])
    .split(area);
    draw_header(f, app, ch[0]);
    draw_tabs(f, app, ch[1]);
    if groups_h > 0 {
        draw_groups(f, app, ch[2]);
    }
    let mut body = ch[3];
    if let Some(fs) = free_space(app) {
        if body.height >= 12 && !app.cleaners_open {
            let p = Layout::vertical([Constraint::Length(3), Constraint::Min(5)]).split(body);
            draw_banner(f, app, p[0], &fs);
            body = p[1];
        }
    }
    // With cached results every view shows at once; only a first-ever
    // start waits for the scan.
    let needs_walk = (matches!(app.tab, LOGS | PROJECTS | FIXES | SERVICES | OVERVIEW)
        && app.cached_at.is_none()
        && app.data.fixes.is_empty()
        && app.data.logs.is_empty())
        || (app.tab == DOCKER && app.data.docker.is_none());
    if app.loading && needs_walk {
        app.page.set(1);
        note_panel(
            f,
            body,
            "Scanning",
            format!(
                "Scanning {} ... {} entries so far. This view needs the fresh scan.\nDisk usage, Activity, Docker and History work already.",
                app.root,
                app.progress.load(Ordering::Relaxed)
            ),
        );
    } else if app.cleaners_open {
        draw_cleaners_explain(f, app, body);
    } else {
        match app.tab {
            BROWSE => draw_browse(f, app, body),
            DISKS => draw_disks(f, app, body),
            ACTIVITY => draw_activity(f, app, body),
            DOCKER => views::draw_docker(f, app, body),
            LOGS => views::draw_logs(f, app, body),
            PROJECTS => match app.project_open {
                Some(i) => draw_project(f, app, i, body),
                None => views::draw_projects(f, app, body),
            },
            SERVICES => draw_services(f, app, body),
            OVERVIEW => views::draw_overview(f, app, body),
            HISTORY => views::draw_history(f, app, body),
            _ => draw_fixes(f, app, body),
        }
    }
    draw_status(f, app, ch[4]);
    draw_keybar(f, app, ch[5], &klines);
    // Modal boxes sit between the header and the key bar.
    let modal_area = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1 + klines.len() as u16),
        ..area
    };
    draw_overlay(f, app, modal_area);
    views::draw_job(f, app, modal_area);
}

fn draw_too_small(f: &mut Frame, area: Rect) {
    let text = format!(
        "Terminal too small: need {}x{}, have {}x{}",
        layout::MIN_W,
        layout::MIN_H,
        area.width,
        area.height
    );
    let w = (widgets::width(&text) as u16 + 4).min(area.width);
    let h = if area.height >= 5 { 5 } else { area.height };
    let r = layout::centered(area, w, h);
    if r.height >= 3 && r.width >= 6 {
        f.render_widget(
            Paragraph::new(vec![Line::from(""), Line::from(text)])
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true })
                .block(framed("dux", "", r.width, t().warn())),
            r,
        );
    } else {
        f.render_widget(
            Paragraph::new(text)
                .style(t().warn())
                .wrap(Wrap { trim: true }),
            area,
        );
    }
}

/// How old the results shown are, for the header (every screen).
fn scan_text(app: &App) -> String {
    let now = crate::util::now_secs();
    if app.loading {
        let n = short_count(app.progress.load(Ordering::Relaxed));
        match app.cached_at.or(app.snapshot_at) {
            Some(at) => format!(
                "results {} old · scanning {n}",
                crate::insight::age_text(at, now)
            ),
            None => format!("scanning {n} entries…"),
        }
    } else if app.data.at > 0 {
        format!("scanned {} ago", crate::insight::age_text(app.data.at, now))
    } else {
        "not scanned yet".into()
    }
}

/// The filesystems worth a gauge: walkable ones, the browsed one first,
/// then the fullest.
fn main_disks(app: &App) -> Vec<&gather::Disk> {
    let mut v: Vec<&gather::Disk> = app
        .data
        .disks
        .iter()
        .filter(|d| crate::attrib::walkable(&d.fstype) && d.usage.total > 0)
        .collect();
    v.sort_by(|a, b| {
        (b.path == app.root)
            .cmp(&(a.path == app.root))
            .then(b.usage.used_pct().total_cmp(&a.usage.used_pct()))
    });
    v
}

/// Header bar: dux and its version, the host, how old the scan is, and a
/// gauge per main filesystem (as many as fit).
fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    f.render_widget(Block::new().style(t().bar()), area);
    let cls = app.cls.get();
    let sep = || Span::styled(" │ ", t().muted());
    let mut left = vec![
        Span::styled(" dux ", t().accent().add_modifier(Modifier::BOLD)),
        Span::styled(env!("CARGO_PKG_VERSION"), t().muted()),
        sep(),
        Span::styled(widgets::trunc_end(&app.host, 24), t().strong()),
        sep(),
        Span::styled(
            scan_text(app),
            if app.loading { t().warn() } else { t().text() },
        ),
    ];
    let left_w: usize = left.iter().map(|s| s.width()).sum();
    let bar_w = if cls == Class::Wide { 10 } else { 6 };
    let mut right: Vec<Span> = Vec::new();
    let mut rw = 0usize;
    for d in main_disks(app) {
        let pct = d.usage.used_pct();
        let label = widgets::trunc_mid(&d.path, if cls == Class::Narrow { 10 } else { 18 });
        let w = widgets::width(&label) + 1 + bar_w + 5 + 2;
        if left_w + rw + w + 2 > usize::from(area.width) {
            break;
        }
        right.push(Span::styled(label, t().text()));
        right.push(Span::raw(" "));
        right.extend(widgets::bar_spans(pct / 100.0, bar_w, t().severity(pct)));
        right.push(Span::styled(
            format!("{:>4.0}%", pct),
            t().severity(pct).add_modifier(Modifier::BOLD),
        ));
        right.push(Span::raw("  "));
        rw += w;
    }
    if left_w > usize::from(area.width) {
        left.truncate(4);
    }
    f.render_widget(Paragraph::new(Line::from(left)), area);
    f.render_widget(
        Paragraph::new(Line::from(right)).alignment(Alignment::Right),
        area,
    );
}

/// Chips on a bar line: returns the spans and each chip's x range.
fn chips(
    items: &[(String, bool)],
    x0: u16,
    key_len: usize,
) -> (Vec<Span<'static>>, Vec<(u16, u16)>) {
    let mut spans = Vec::new();
    let mut zones = Vec::new();
    let mut x = x0;
    for (label, on) in items {
        let w = widgets::width(label) as u16 + 2;
        if *on {
            spans.push(Span::styled(format!(" {label} "), t().selected()));
        } else {
            let k: String = label.chars().take(key_len).collect();
            let rest: String = label.chars().skip(key_len).collect();
            spans.push(Span::styled(
                format!(" {k}"),
                t().accent().add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(format!("{rest} "), t().text()));
        }
        spans.push(Span::raw(" "));
        zones.push((x, w));
        x += w + 1;
    }
    (spans, zones)
}

/// The tab bar: the five views (spec UI-1); shorter labels when narrow.
fn draw_tabs(f: &mut Frame, app: &App, area: Rect) {
    f.render_widget(Block::new().style(t().bar()), area);
    let full: usize = VIEWS.iter().map(|v| widgets::width(v) + 3).sum();
    let labels = if app.cls.get() != Class::Narrow && full + 2 <= usize::from(area.width) {
        VIEWS
    } else {
        VIEWS_SHORT
    };
    let active = view_of(app.tab);
    let items: Vec<(String, bool)> = labels
        .iter()
        .enumerate()
        .map(|(i, l)| (l.to_string(), i == active))
        .collect();
    let (mut spans, zones) = chips(&items, area.x + 1, 1);
    spans.insert(0, Span::raw(" "));
    for (i, (x, w)) in zones.into_iter().enumerate() {
        if x + w <= area.x + area.width {
            app.hits
                .borrow_mut()
                .push((Rect::new(x, area.y, w, 1), Hit::View(i)));
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The parts of the group line: (screen, text). "o Overview", "d Docker 13.2 GiB"...
fn group_parts(app: &App) -> Vec<(usize, String)> {
    let sizes = views::overview_rows(app);
    let with_size = app.cls.get() != Class::Narrow;
    GROUPS
        .iter()
        .map(|&(scr, name, k)| {
            let size = sizes
                .iter()
                .find(|g| g.screen == scr)
                .filter(|_| with_size)
                .map(|g| format!(" {}", human(g.bytes as i64)))
                .unwrap_or_default();
            (scr, format!("{k} {name}{size}"))
        })
        .collect()
}

/// View 3's group line: one letter opens each group (spec UI-7).
fn draw_groups(f: &mut Frame, app: &App, area: Rect) {
    f.render_widget(Block::new().style(t().base()), area);
    let parts = group_parts(app);
    let items: Vec<(String, bool)> = parts
        .iter()
        .map(|(scr, txt)| (txt.clone(), *scr == app.tab))
        .collect();
    let lead = "  groups ";
    let (mut spans, zones) = chips(&items, area.x + lead.len() as u16, 1);
    spans.insert(0, Span::styled(lead, t().muted()));
    for ((x, w), (scr, _)) in zones.into_iter().zip(&parts) {
        if x + w <= area.x + area.width {
            app.hits
                .borrow_mut()
                .push((Rect::new(x, area.y, w, 1), Hit::Group(*scr)));
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// A disk at or over 90 % used: (mount, used %, free bytes, SAFE bytes
/// cleanup can free).
struct FreeSpace {
    path: String,
    pct: f64,
    avail: u64,
    safe: u64,
}

const FULL_PCT: f64 = 90.0;

fn free_space(app: &App) -> Option<FreeSpace> {
    let d = main_disks(app)
        .into_iter()
        .filter(|d| d.usage.used_pct() >= FULL_PCT)
        .max_by(|a, b| a.usage.used_pct().total_cmp(&b.usage.used_pct()))?;
    Some(FreeSpace {
        path: d.path.clone(),
        pct: d.usage.used_pct(),
        avail: d.usage.avail,
        safe: safe_fixes(app)
            .iter()
            .map(|&i| app.data.fixes[i].frees)
            .sum(),
    })
}

/// The SAFE suggestions that can be applied (not on the never-touch list).
fn safe_fixes(app: &App) -> Vec<usize> {
    (0..app.data.fixes.len())
        .filter(|&i| {
            let x = &app.data.fixes[i];
            x.item.is_some() && x.safety == Safety::Safe && !app.fix_protected(x)
        })
        .collect()
}

/// "Free space now": a disk is (nearly) full; one key goes to Cleanup with
/// every SAFE item picked. Applying still asks first.
fn draw_banner(f: &mut Frame, app: &App, area: Rect, fs: &FreeSpace) {
    let sev = if fs.pct >= 95.0 {
        t().crit()
    } else {
        t().warn()
    };
    let block = framed("Free space now", "", area.width, sev);
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Three lengths: full, a shorter path, then short words.
    let line = |tier: u8| {
        let short = tier == 2;
        let path = match tier {
            0 => fs.path.clone(),
            1 => widgets::trunc_mid(&fs.path, 24),
            _ => widgets::trunc_mid(&fs.path, 16),
        };
        let mut spans = vec![
            Span::raw(" "),
            Span::styled(
                format!("{path} is {:.0}% full", fs.pct),
                sev.add_modifier(Modifier::BOLD),
            ),
        ];
        if !short {
            spans.push(Span::styled(
                format!(" ({} free)", human(fs.avail as i64)),
                t().muted(),
            ));
        }
        spans.push(Span::styled(" · ", t().muted()));
        let (what, style) = if fs.safe > 0 {
            (
                if short {
                    format!("SAFE frees {}", human(fs.safe as i64))
                } else {
                    format!("SAFE cleanup can free {}", human(fs.safe as i64))
                },
                t().ok().add_modifier(Modifier::BOLD),
            )
        } else if app.loading && app.data.fixes.is_empty() {
            ("measuring what is SAFE…".to_string(), t().text())
        } else {
            ("nothing SAFE to clean".to_string(), t().text())
        };
        spans.push(Span::styled(what, style));
        spans.push(Span::raw("  "));
        spans.push(Span::styled(" F ", t().key()));
        spans.push(Span::styled(
            match tier {
                0 => " pick them in Cleanup (asks first)",
                1 => " pick them in Cleanup",
                _ => " Free space",
            },
            t().text(),
        ));
        Line::from(spans)
    };
    let l = (0..3)
        .map(line)
        .find(|l| l.width() <= usize::from(inner.width))
        .unwrap_or_else(|| line(2));
    f.render_widget(Paragraph::new(l), inner);
    app.hits.borrow_mut().push((area, Hit::Banner));
}

/// Which page of how many, for the status line.
fn page_text(app: &App) -> String {
    // The list the screen shows: a sub-page has its own, or none.
    let (rows, sel) = if app.cleaners_open {
        (app.cleaners.len(), app.cleaners_sel)
    } else if app.tab == PROJECTS && app.project_open.is_some() {
        (app.project_marks.len(), app.project_sel)
    } else if app.tab == DOCKER && app.v.ddetail.is_some() {
        return String::new();
    } else {
        (app.rows(), app.sel[app.tab])
    };
    let page = app.page.get().max(1);
    if rows <= page {
        return String::new();
    }
    let sel = sel.min(rows.saturating_sub(1));
    format!(" page {}/{} ", sel / page + 1, rows.div_ceil(page))
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = Vec::new();
    if !app.message.is_empty() {
        spans.push(Span::styled(
            " › ",
            t().accent().add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(app.message.clone(), t().warn()));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
    let p = page_text(app);
    if !p.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(p, t().muted())).alignment(Alignment::Right),
            area,
        );
    }
}

/// The key bar of the current screen. Letters and digits only, never
/// F-keys (spec UI-2). `?` Help, `q` Quit and the screen's main action are
/// always shown; the rest wraps to a second line or is dropped from the end.
fn keybar(app: &App) -> Vec<KeyItem> {
    let k = |key, name| KeyItem {
        key,
        name,
        keep: false,
    };
    let main = |key, name| KeyItem {
        key,
        name,
        keep: true,
    };
    let mut v = vec![main("?", "Help")];
    if app.cleaners_open {
        v.extend([main("Esc", "Back"), main("q", "Quit")]);
        return v;
    }
    match app.tab {
        BROWSE => v.extend([
            main("Enter", "Open"),
            k("d", "Disk"),
            k("i", "Info"),
            k("n", "Never-touch"),
            k("u", "Update folder"),
        ]),
        DISKS => v.extend([main("Enter", "Browse"), main("Esc", "Back")]),
        PROJECTS if app.project_open.is_some() => v.extend([
            main("A", "Apply"),
            k("x", "Remove"),
            k("u", "Keep"),
            k("a", "All"),
            k("n", "Never-touch"),
            main("Esc", "Back"),
        ]),
        PROJECTS => v.extend([
            main("Enter", "Open"),
            k("Space", "Pick"),
            k("a", "All"),
            k("c", "Clear"),
            main("A", "Clean picked"),
            k("g", "Next group"),
        ]),
        OVERVIEW => v.extend([main("Enter", "Open"), k("g", "Next group")]),
        DOCKER if app.v.ddetail.is_some() => v.extend([
            main("Esc", "Back"),
            k("t", "Truncate log"),
            k("x", "Remove"),
        ]),
        DOCKER if app.v.dsub == views::D_IMAGES => v.extend([
            main("A", "Apply picked"),
            k("Space", "Pick"),
            k("a", "All unused"),
            k("u", "Remove unused"),
            k("←→", "Pages"),
        ]),
        DOCKER => v.extend([
            main("Enter", "Details"),
            k("←→", "Pages"),
            k("t", "Truncate log"),
            k("x", "Remove"),
            k("b", "Build cache"),
        ]),
        LOGS => v.extend([
            main("Enter", "Open"),
            k("t", "Truncate"),
            k("x", "Remove rotated"),
            k("v", "Vacuum journal"),
        ]),
        SERVICES => v.extend([main("Esc", "Overview")]),
        ACTIVITY => v.extend([
            main("f", if app.frozen { "Unfreeze" } else { "Freeze" }),
            k("+/-", "Speed"),
        ]),
        FIXES => v.extend([
            main("A", "Apply"),
            k("Space", "Pick"),
            k("Enter", "Open"),
            k("s", "All SAFE"),
            k("a", "All but RISKY"),
            k("c", "Clear"),
            k("n", "Never-touch"),
            k("e", "Explain"),
        ]),
        _ => {}
    }
    if free_space(app).is_some() && app.tab != FIXES {
        v.push(k("F", "Free space"));
    }
    v.extend([k("R", "Rescan"), main("q", "Quit")]);
    v
}

/// The first key a key bar label stands for.
#[cfg(test)]
fn keybar_code(k: &str) -> Option<KeyCode> {
    widgets::key_zones(k).first().map(|z| z.2)
}

fn draw_keybar(f: &mut Frame, app: &App, area: Rect, lines: &[Vec<(KeyItem, u16)>]) {
    for (li, line) in lines.iter().enumerate() {
        let y = area.y + li as u16;
        if y >= area.y + area.height {
            break;
        }
        let mut spans = Vec::new();
        for (k, x) in line {
            spans.push(Span::styled(format!(" {} ", k.key), t().key()));
            spans.push(Span::styled(format!(" {} ", k.name), t().muted()));
            spans.push(Span::raw(" "));
            let x0 = area.x + x;
            let w = widgets::key_w(k);
            for (a, b, code) in widgets::key_zones(k.key) {
                let end = b.min(w);
                if end > a {
                    app.hits
                        .borrow_mut()
                        .push((Rect::new(x0 + a, y, end - a, 1), Hit::Key(code)));
                }
            }
        }
        f.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(area.x, y, area.width, 1),
        );
    }
}

// -------------------------------------------------------------- screens ---

fn draw_services(f: &mut Frame, app: &App, body: Rect) {
    let (list, detail) = layout::split_detail(body, app.cls.get(), 8, 56);
    let total: u64 = app.data.services.iter().map(|s| s.total).sum();
    let cols = [
        col("service", 18).flex(),
        col("total", 11).r(),
        col("data", 11).r().p(3),
        col("logs", 11).r().p(2),
        col("folders", 16).flex().mid().p(1),
    ];
    render_list(
        f,
        app,
        list,
        panel(
            "Services",
            &format!(
                "{} running · {}",
                app.data.services.len(),
                human(total as i64)
            ),
            list.width,
            true,
        ),
        ListView {
            list: Some(List::Screen(SERVICES)),
            cols: &cols,
            n: app.data.services.len(),
            sel: app.sel[SERVICES],
            empty: "No running service uses disk space dux can attribute.",
        },
        |i| {
            let s = &app.data.services[i];
            let data: u64 = s.folders.iter().map(|(_, b)| b).sum();
            (
                vec![
                    tx(s.name.clone()),
                    tx(human(s.total as i64)),
                    tx(human(data as i64)),
                    tx(human(s.logs as i64)),
                    tx(s.folders
                        .iter()
                        .map(|(p, _)| p.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")),
                ],
                t().text(),
            )
        },
    );
    if let Some(d) = detail {
        let mut lines = Vec::new();
        if let Some(s) = app.data.services.get(app.sel[SERVICES]) {
            lines.push(kv("service", s.name.clone()));
            lines.push(kv(
                "uses",
                format!("{} · logs {}", human(s.total as i64), human(s.logs as i64)),
            ));
            for (p, b) in s.folders.iter().take(6) {
                lines.push(kv("folder", format!("{:>10}  {p}", human(*b as i64))));
            }
        }
        let both = views::docker_in_services(app);
        if both > 0 {
            lines.push(Line::from(""));
            lines.push(Line::styled(
                format!(
                    "{} of the Services total is Docker's data, also counted under Docker.",
                    human(both as i64)
                ),
                t().muted(),
            ));
        }
        detail_panel(f, d, "Details", lines);
    }
}

fn draw_browse(f: &mut Frame, app: &App, body: Rect) {
    let (list, detail) = layout::split_detail(body, app.cls.get(), 7, 56);
    let sum: u64 = app.entries.iter().map(|e| e.bytes).sum::<u64>();
    let total = sum.max(1);
    let biggest = app
        .entries
        .iter()
        .map(|e| e.bytes)
        .max()
        .unwrap_or(1)
        .max(1);
    let now = crate::util::now_secs();
    let right = format!(
        "{} · {} entries · biggest first{}",
        human(sum as i64),
        app.entries.len(),
        if app.loading { " · scanning" } else { "" }
    );
    let room = usize::from(list.width).saturating_sub(widgets::width(&right) + 10);
    let title = widgets::trunc_mid(&app.cwd, room.max(12));
    let cols = [
        col("size", 11).r(),
        col("share", 18).p(3),
        col("items", 9).r().p(1),
        col("age", 6).r().p(2),
        col("name", 24).flex(),
    ];
    // Rows are built for the visible page only: a folder can hold a
    // million entries.
    render_list(
        f,
        app,
        list,
        panel(&title, &right, list.width, true),
        ListView {
            list: Some(List::Screen(BROWSE)),
            cols: &cols,
            n: app.entries.len(),
            sel: app.sel[BROWSE],
            empty: "This folder is empty (or cannot be read).",
        },
        |i| {
            let e = &app.entries[i];
            let path = e.path.to_string_lossy();
            let never = crate::protect::covered(&app.protected, &path);
            let size = if e.is_dir && e.bytes == 0 && app.loading {
                "…".to_string()
            } else {
                human(e.bytes as i64)
            };
            let style = if never {
                t().never()
            } else if e.is_dir {
                t().strong()
            } else {
                t().text()
            };
            (
                vec![
                    tx(size),
                    Cx::Bar {
                        pct: pct_of(e.bytes, total),
                        fill: e.bytes as f64 / biggest as f64,
                        style: t().accent(),
                    },
                    tx(if e.is_dir {
                        e.items.to_string()
                    } else {
                        String::new()
                    }),
                    tx(crate::insight::age_text(e.mtime, now)),
                    tx(format!(
                        "{}{}{}",
                        e.name,
                        if e.is_dir { "/" } else { "" },
                        if never { "  [never touch]" } else { "" }
                    )),
                ],
                style,
            )
        },
    );
    if let Some(d) = detail {
        let lines = match app.selected_entry() {
            Some(e) => {
                let path = e.path.to_string_lossy();
                let mut v = vec![
                    kv("path", path.to_string()),
                    kv(
                        "size",
                        format!(
                            "{} · {:.1}% of this folder{}",
                            human(e.bytes as i64),
                            pct_of(e.bytes, total),
                            if e.is_dir {
                                format!(" · {} items", e.items)
                            } else {
                                String::new()
                            }
                        ),
                    ),
                    kv(
                        "changed",
                        format!("{} ago", crate::insight::age_text(e.mtime, now)),
                    ),
                ];
                if let Some(c) = crate::attrib::culprit_for(&path) {
                    v.push(kv("known as", format!("{}: {}", c.label, c.fix)));
                }
                v.push(kv(
                    "never-touch",
                    if crate::protect::covered(&app.protected, &path) {
                        "yes (n takes it off)"
                    } else {
                        "no (n puts it on)"
                    },
                ));
                v
            }
            None => vec![Line::styled("Nothing selected.", t().muted())],
        };
        detail_panel(f, d, "Selected", lines);
    }
}

fn draw_disks(f: &mut Frame, app: &App, body: Rect) {
    let cols = [
        col("mount", 14).flex().mid(),
        col("type", 9).p(1),
        col("size", 11).r().p(2),
        col("used", 11).r().p(2),
        col("free", 11).r(),
        col("use", 20),
        col("inodes", 7).r().p(1),
    ];
    render_list(
        f,
        app,
        body,
        panel("Disks", "live · Enter browses one", body.width, true),
        ListView {
            list: Some(List::Screen(DISKS)),
            cols: &cols,
            n: app.data.disks.len(),
            sel: app.sel[DISKS],
            empty: "No filesystems found.",
        },
        |i| {
            let d = &app.data.disks[i];
            let p = d.usage.used_pct();
            (
                vec![
                    tx(d.path.clone()),
                    tx(d.fstype.clone()),
                    tx(human(d.usage.total as i64)),
                    tx(human(d.usage.used as i64)),
                    tx(human(d.usage.avail as i64)),
                    Cx::Bar {
                        pct: p,
                        fill: p / 100.0,
                        style: t().severity(p),
                    },
                    tx(d.usage
                        .inode_pct()
                        .map(|x| format!("{x:.1}%"))
                        .unwrap_or_else(|| "-".into())),
                ],
                if d.path == app.root {
                    t().strong()
                } else {
                    t().text()
                },
            )
        },
    );
}

fn draw_project(f: &mut Frame, app: &App, i: usize, body: Rect) {
    let Some(p) = app.data.projects.get(i) else {
        return;
    };
    let now = crate::util::now_secs();
    let (list, info) = layout::split_detail(body, app.cls.get(), 8, 60);
    let remove: u64 = p
        .artifact_dirs
        .iter()
        .zip(&app.project_marks)
        .filter(|(_, m)| **m == Mark::Remove)
        .map(|((_, b), _)| *b)
        .sum();
    let cols = [
        col("action", 11),
        col("size", 11).r(),
        col("build output / cache folder", 20).flex().mid(),
    ];
    render_list(
        f,
        app,
        list,
        panel(
            &format!("Project {}", p.name),
            &format!("{} marked for removal", human(remove as i64)),
            list.width,
            true,
        ),
        ListView {
            list: Some(List::Project),
            cols: &cols,
            n: p.artifact_dirs.len(),
            sel: app.project_sel,
            empty: "No build output or cache folders in this project.",
        },
        |k| {
            let (d, b) = &p.artifact_dirs[k];
            let (label, style) = match app.project_marks.get(k).copied().unwrap_or(Mark::Keep) {
                Mark::Remove => ("REMOVE", t().warn().add_modifier(Modifier::BOLD)),
                Mark::Keep => ("keep", t().text()),
                Mark::Never => ("NEVER TOUCH", t().never()),
            };
            (
                vec![
                    tx(label),
                    tx(human(*b as i64)),
                    tx(d.strip_prefix(&p.path)
                        .unwrap_or(d)
                        .trim_start_matches('/')
                        .to_string()),
                ],
                style,
            )
        },
    );
    if let Some(r) = info {
        let lines = vec![
            kv("project", format!("{} · {}", p.name, p.type_label())),
            kv(
                "about",
                if p.description.is_empty() {
                    "(no description in the manifest)".to_string()
                } else {
                    p.description.clone()
                },
            ),
            kv("path", p.path.clone()),
            kv(
                "git",
                format!(
                    "branch {} · remote {}",
                    p.branch.as_deref().unwrap_or("-"),
                    p.remote.as_deref().unwrap_or("-")
                ),
            ),
            kv(
                "size",
                format!(
                    "total {} · source {} · build/caches {} · git {}",
                    human(p.total as i64),
                    human(p.source() as i64),
                    human(p.artifacts as i64),
                    human(p.git as i64)
                ),
            ),
            kv(
                "active",
                format!(
                    "last change {} ago",
                    crate::insight::age_text(p.last_activity, now)
                ),
            ),
            Line::styled(
                "Folders marked REMOVE are rebuilt by the project's own tools.",
                t().muted(),
            ),
        ];
        detail_panel(f, r, "About", lines);
    }
}

/// One row of the folded Cleanup list (spec A6.25).
#[derive(Clone, Debug, PartialEq)]
enum CRow {
    /// A category with its total; Enter opens it.
    Cat(&'static str),
    /// One suggestion (index into data.fixes).
    Item(usize),
    /// The items under 10 MiB of a category, counted together.
    Small(&'static str),
}

const SMALL: u64 = 10 << 20;

fn cleanup_rows(app: &App) -> Vec<CRow> {
    let mut cats: Vec<(&'static str, u64, bool)> = Vec::new();
    for x in &app.data.fixes {
        let c = crate::fix::group(x);
        let b = if x.item.is_some() { x.frees } else { 0 };
        match cats.iter_mut().find(|e| e.0 == c) {
            Some(e) => e.1 += b,
            None => cats.push((c, b, x.item.is_some())),
        }
    }
    // Biggest first; categories with nothing to apply at the end.
    cats.sort_by_key(|(c, b, _)| (*b == 0, std::cmp::Reverse(*b), *c));
    let mut out = Vec::new();
    for (c, _, _) in cats {
        out.push(CRow::Cat(c));
        if !app.open_cats.contains(c) {
            continue;
        }
        let mut items: Vec<usize> = (0..app.data.fixes.len())
            .filter(|&i| crate::fix::group(&app.data.fixes[i]) == c)
            .collect();
        items.sort_by_key(|&i| std::cmp::Reverse(app.data.fixes[i].frees));
        let small = items
            .iter()
            .filter(|&&i| app.data.fixes[i].item.is_some() && app.data.fixes[i].frees < SMALL)
            .count();
        for i in items {
            let x = &app.data.fixes[i];
            if x.item.is_none() || x.frees >= SMALL || small <= 1 {
                out.push(CRow::Item(i));
            }
        }
        if small > 1 {
            out.push(CRow::Small(c));
        }
    }
    out
}

/// The suggestions a row stands for.
fn row_fixes(app: &App, r: &CRow) -> Vec<usize> {
    match r {
        CRow::Item(i) => vec![*i],
        CRow::Cat(c) => (0..app.data.fixes.len())
            .filter(|&i| crate::fix::group(&app.data.fixes[i]) == *c)
            .collect(),
        CRow::Small(c) => (0..app.data.fixes.len())
            .filter(|&i| {
                let x = &app.data.fixes[i];
                crate::fix::group(x) == *c && x.item.is_some() && x.frees < SMALL
            })
            .collect(),
    }
}

fn pickable(app: &App, i: usize) -> bool {
    app.data
        .fixes
        .get(i)
        .is_some_and(|x| x.item.is_some() && !app.fix_protected(x))
}

fn draw_cleaners_explain(f: &mut Frame, app: &App, body: Rect) {
    let (list, detail) = layout::split_detail(body, app.cls.get(), 13, 70);
    let cols = [
        col("status", 11),
        col("safety", 8).p(2),
        col("eligible", 11).r(),
        col("rule (owner) [reason]", 24).flex(),
    ];
    let sel = app.cleaners_sel.min(app.cleaners.len().saturating_sub(1));
    render_list(
        f,
        app,
        list,
        panel(
            "Cleaner explanations",
            if app.rx_cleaners.is_some() {
                "refreshing…"
            } else {
                "read-only"
            },
            list.width,
            true,
        ),
        ListView {
            list: Some(List::Cleaners),
            cols: &cols,
            n: app.cleaners.len(),
            sel,
            empty: if app.rx_cleaners.is_some() {
                "Collecting cleaner plans in the background..."
            } else {
                "No cleaner plans to show (check [cleaners] enabled or run `dux cleaners list`)."
            },
        },
        |i| {
            let p = &app.cleaners[i];
            use crate::cleaners::preview::Status;
            let style = match p.status {
                Status::Eligible => t().ok(),
                Status::Blocked => t().warn(),
                Status::Unavailable => t().muted(),
                Status::Invalid => t().crit(),
                Status::Disabled => t().never(),
            };
            (
                vec![
                    tx(p.status.as_str()),
                    tx(p.safety.as_str()),
                    tx(p.eligible_bytes()
                        .map(|b| human(b as i64))
                        .unwrap_or_else(|| "?".into())),
                    tx(format!(
                        "{} (uid {}){}",
                        clean_text_ui(&p.id),
                        p.owner_uid,
                        p.reason
                            .map(|r| format!(" [{}]", r.as_str()))
                            .unwrap_or_default()
                    )),
                ],
                style,
            )
        },
    );
    if let Some(d) = detail {
        let text = app
            .cleaners
            .get(sel)
            .map(crate::cleaners::preview::cleaner_explanation_text)
            .unwrap_or_default();
        f.render_widget(
            Paragraph::new(text)
                .style(t().text())
                .wrap(Wrap { trim: false })
                .block(
                    panel(
                        "Explanation · recovery · exclusions",
                        "no apply here",
                        d.width,
                        false,
                    )
                    .padding(Padding::horizontal(1)),
                ),
            d,
        );
    }
}

fn clean_text_ui(s: &str) -> String {
    s.chars().flat_map(|c| c.escape_debug()).collect()
}

fn draw_fixes(f: &mut Frame, app: &App, body: Rect) {
    let (list, detail) = layout::split_detail(body, app.cls.get(), 6, 56);
    let rows_model = cleanup_rows(app);
    let sel = app.sel[FIXES].min(rows_model.len().saturating_sub(1));
    let mark_of = |idx: &[usize]| {
        let can: Vec<usize> = idx.iter().copied().filter(|&i| pickable(app, i)).collect();
        let on = can
            .iter()
            .filter(|&&i| app.picked.get(i).copied().unwrap_or(false))
            .count();
        if can.is_empty() {
            " - "
        } else if on == can.len() {
            "[x]"
        } else if on > 0 {
            "[~]"
        } else {
            "[ ]"
        }
    };
    let (n, b, _) = app.picked_total();
    let total: u64 = app
        .data
        .fixes
        .iter()
        .filter(|x| x.item.is_some() && !app.fix_protected(x))
        .map(|x| x.frees)
        .sum();
    let cols = [
        col("pick", 4),
        col("rating", 7).p(2),
        col("frees", 11).r(),
        col("category / what", 20).flex(),
    ];
    render_list(
        f,
        app,
        list,
        panel(
            "Cleanup",
            &format!(
                "up to {} · {n} picked, {}",
                human(total as i64),
                human(b as i64)
            ),
            list.width,
            true,
        ),
        ListView {
            list: Some(List::Screen(FIXES)),
            cols: &cols,
            n: rows_model.len(),
            sel,
            empty: "Nothing to clean was found.",
        },
        |k| {
            let r = &rows_model[k];
            let idx = row_fixes(app, r);
            let bytes: u64 = idx
                .iter()
                .filter(|&&i| app.data.fixes[i].item.is_some())
                .map(|&i| app.data.fixes[i].frees)
                .sum();
            match r {
                CRow::Cat(c) => {
                    let open = app.open_cats.contains(c);
                    let worst = idx
                        .iter()
                        .map(|&i| app.data.fixes[i].safety)
                        .max()
                        .unwrap_or(Safety::Safe);
                    (
                        vec![
                            tx(mark_of(&idx)),
                            tx(""),
                            tx(human(bytes as i64)),
                            tx(format!(
                                "{} {c} ({})",
                                if open { "▾" } else { "▸" },
                                idx.len()
                            )),
                        ],
                        t().safety(worst).add_modifier(Modifier::BOLD),
                    )
                }
                CRow::Small(_) => (
                    vec![
                        tx(mark_of(&idx)),
                        tx(""),
                        tx(human(bytes as i64)),
                        tx(format!(
                            "    {} smaller items (under 10 MiB each)",
                            idx.len()
                        )),
                    ],
                    t().muted(),
                ),
                CRow::Item(i) => {
                    let x = &app.data.fixes[*i];
                    let never = app.fix_protected(x);
                    (
                        vec![
                            tx(mark_of(&idx)),
                            tx(x.safety.label()),
                            tx(human(x.frees as i64)),
                            tx(format!(
                                "    {}{}",
                                if never { "[never touch] " } else { "" },
                                x.title
                            )),
                        ],
                        if never {
                            t().never()
                        } else {
                            t().safety(x.safety)
                        },
                    )
                }
            }
        },
    );
    if let Some(d) = detail {
        let lines: Vec<Line> = match rows_model.get(sel) {
            Some(CRow::Item(i)) => app
                .data
                .fixes
                .get(*i)
                .map(|x| {
                    let mut v = vec![
                        Line::from(vec![
                            Span::styled(x.safety.label().to_string(), t().safety(x.safety).add_modifier(Modifier::BOLD)),
                            Span::styled(format!("  frees {}", human(x.frees as i64)), t().muted()),
                        ]),
                        kv("why", x.why.clone()),
                        kv("undo", x.undo.clone()),
                    ];
                    if let Some(m) = &x.manual {
                        v.push(kv("by hand", m.clone()));
                    }
                    v
                })
                .unwrap_or_default(),
            Some(CRow::Cat(c)) => vec![Line::from(format!("{c}: Enter opens or closes it; Space picks every SAFE and CAUTION item in it (RISKY ones are picked one by one)."))],
            Some(CRow::Small(c)) => vec![Line::from(format!("Every {c} item under 10 MiB, picked together with Space."))],
            None => Vec::new(),
        };
        detail_panel(f, d, "What it does", lines);
    }
}

fn draw_activity(f: &mut Frame, app: &App, body: Rect) {
    let l = &app.live;
    let rate = crate::live::rate_text;
    let cls = app.cls.get();
    let (tr, tw) = l
        .disks
        .iter()
        .fold((0.0, 0.0), |a, x| (a.0 + x.read_bps, a.1 + x.write_bps));
    // Rows of panels, the least important dropped first when short.
    let h = body.height;
    let show_bottom = h >= 34;
    let show_detail = h >= 24;
    let top_h = if cls == Class::Narrow { 6 } else { 8 };
    let mut cons = vec![Constraint::Length(top_h), Constraint::Min(6)];
    if show_detail {
        cons.push(Constraint::Length(8));
    }
    if show_bottom {
        cons.push(Constraint::Length(9));
    }
    let rows = Layout::vertical(cons).split(body);
    let io_title = format!(
        "read {} · write {} · {}",
        rate(tr),
        rate(tw),
        if app.frozen {
            "FROZEN (f)".to_string()
        } else {
            format!("every {} s", app.every.as_secs())
        }
    );
    let (io, procs) = if cls == Class::Narrow {
        (rows[0], None)
    } else {
        let p = Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)])
            .split(rows[0]);
        (p[0], Some(p[1]))
    };
    let io_cols = [
        col("disk", 8).flex(),
        col("read", 13).r(),
        col("write", 13).r(),
    ];
    render_list(
        f,
        app,
        io,
        panel("Disk I/O", &io_title, io.width, false),
        ListView {
            list: None,
            cols: &io_cols,
            n: l.disks.len(),
            sel: 0,
            empty: "Sampling…",
        },
        |i| {
            let x = &l.disks[i];
            (
                vec![
                    tx(x.name.clone()),
                    tx(rate(x.read_bps)),
                    tx(rate(x.write_bps)),
                ],
                t().text(),
            )
        },
    );
    if let Some(pr) = procs {
        let cols = [
            col("writes", 13).r(),
            col("reads", 13).r().p(3),
            col("pid", 7).r().p(2),
            col("process", 16),
            col("service / container", 12).flex().p(1),
        ];
        render_list(
            f,
            app,
            pr,
            panel("Who is writing and reading now", "", pr.width, false),
            ListView {
                list: None,
                cols: &cols,
                n: l.procs.len(),
                sel: 0,
                empty: "No process is doing disk I/O right now.",
            },
            |i| {
                let p = &l.procs[i];
                (
                    vec![
                        tx(rate(p.write_bps)),
                        tx(rate(p.read_bps)),
                        tx(p.pid.to_string()),
                        tx(p.name.clone()),
                        tx(p.unit.clone()),
                    ],
                    t().text(),
                )
            },
        );
    }
    let (wr, rd) = if cls == Class::Narrow {
        (rows[1], None)
    } else {
        let p = Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)])
            .split(rows[1]);
        (p[0], Some(p[1]))
    };
    let wcols = [
        col("write", 13).r(),
        col("growth", 13).r().p(2),
        col("size", 11).r().p(3),
        col("pid process", 16).p(1),
        col("file being written", 16).flex().mid(),
    ];
    render_list(
        f,
        app,
        wr,
        panel("Writing now", "↑↓ selects a writer", wr.width, true),
        ListView {
            list: Some(List::Screen(ACTIVITY)),
            cols: &wcols,
            n: l.writing.len(),
            sel: app.sel[ACTIVITY],
            empty: "No file is being written right now.",
        },
        |i| {
            let x = &l.writing[i];
            (
                vec![
                    tx(rate(x.write_bps)),
                    tx(if x.growth_bps > 0.0 {
                        format!("+{}", rate(x.growth_bps))
                    } else {
                        "-".into()
                    }),
                    tx(human(x.size as i64)),
                    tx(format!("{} {}", x.pid, x.process)),
                    tx(x.path.clone()),
                ],
                t().text(),
            )
        },
    );
    if let Some(rd) = rd {
        let cols = [
            col("read", 13).r(),
            col("pid process", 16).p(1),
            col("file being read", 16).flex().mid(),
        ];
        render_list(
            f,
            app,
            rd,
            panel("Reading now", "", rd.width, false),
            ListView {
                list: None,
                cols: &cols,
                n: l.reading.len(),
                sel: 0,
                empty: "No file is being read right now.",
            },
            |i| {
                let x = &l.reading[i];
                (
                    vec![
                        tx(rate(x.read_bps)),
                        tx(format!("{} {}", x.pid, x.process)),
                        tx(x.path.clone()),
                    ],
                    t().text(),
                )
            },
        );
    }
    if show_detail {
        let detail: Vec<Line> = match l
            .writing
            .get(app.sel[ACTIVITY])
            .and_then(|w| crate::live::details(w.pid).map(|d| (w, d)))
        {
            Some((w, d)) => vec![
                kv(
                    "file",
                    format!(
                        "{}  ({}, writing {}, growing {})",
                        w.path,
                        human(w.size as i64),
                        rate(w.write_bps),
                        rate(w.growth_bps)
                    ),
                ),
                kv(
                    "writer",
                    format!(
                        "pid {} {}  user {}  running {}  threads {}  memory {}",
                        d.pid,
                        d.name,
                        d.user,
                        crate::insight::age_text(
                            crate::util::now_secs() - d.running_secs as i64,
                            crate::util::now_secs()
                        ),
                        d.threads,
                        human(d.rss_bytes as i64)
                    ),
                ),
                kv("command", d.cmdline.clone()),
                kv(
                    "parent",
                    format!(
                        "pid {} {}   service/container {}   cwd {}",
                        d.ppid,
                        d.parent,
                        if w.unit.is_empty() {
                            d.unit.clone()
                        } else {
                            w.unit.clone()
                        },
                        d.cwd
                    ),
                ),
                Line::from(vec![
                    Span::styled(format!("{:<11} ", "next"), t().muted()),
                    Span::styled(crate::live::next_steps(&d), t().accent()),
                ]),
            ],
            None => vec![Line::styled(
                if l.seconds == 0.0 {
                    "Sampling... (refreshes every second)"
                } else {
                    "No file is being written right now."
                },
                t().muted(),
            )],
        };
        detail_panel(f, rows[2], "Writer details", detail);
    }
    if show_bottom {
        let r = rows[rows.len() - 1];
        let bot =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).split(r);
        let gcols = [
            col("grew", 11).r(),
            col("size", 11).r().p(2),
            col("file", 16).flex().mid(),
        ];
        render_list(
            f,
            app,
            bot[0],
            panel("Growing now", "last minute", bot[0].width, false),
            ListView {
                list: None,
                cols: &gcols,
                n: l.grown_minute.len(),
                sel: 0,
                empty: "Nothing grew in the last minute.",
            },
            |i| {
                let (p, g, s) = &l.grown_minute[i];
                (
                    vec![
                        tx(format!("+{}", human(*g))),
                        tx(human(*s as i64)),
                        tx(p.clone()),
                    ],
                    t().text(),
                )
            },
        );
        let since = match app.changes_at {
            Some(at) => format!("since the snapshot {} ago", crate::util::ago(at)),
            None if app.loading => "scanning...".to_string(),
            None => "no sentinel snapshot yet".to_string(),
        };
        let ccols = [
            col("change", 11).r(),
            col("now", 11).r().p(2),
            col("folder", 16).flex().mid(),
        ];
        render_list(
            f,
            app,
            bot[1],
            panel("Biggest changes", &since, bot[1].width, false),
            ListView {
                list: None,
                cols: &ccols,
                n: app.changes.len().min(30),
                sel: 0,
                empty: "",
            },
            |i| {
                let c = &app.changes[i];
                let dl = c.delta();
                (
                    vec![
                        tx(format!(
                            "{}{}",
                            if dl >= 0 { "+" } else { "-" },
                            crate::util::human_magnitude(dl)
                        )),
                        tx(human(c.after as i64)),
                        tx(c.path.clone()),
                    ],
                    if dl >= 0 { t().warn() } else { t().ok() },
                )
            },
        );
    }
}

// ------------------------------------------------------------- overlays ---

fn draw_overlay(f: &mut Frame, app: &App, area: Rect) {
    let say = |s: String| Line::from(s);
    let keyline = |k: &str, rest: &str, style: Style| {
        Line::from(vec![
            Span::styled(format!(" {k} "), t().key()),
            Span::styled(format!(" {rest}"), style),
        ])
    };
    match &app.overlay {
        Overlay::None => {}
        Overlay::ApplyFixes {
            items,
            bytes,
            risky,
            cautions,
        } => {
            let mut lines = vec![
                Line::styled(
                    format!(
                        "Apply {} fixes, freeing about {}?",
                        items.len(),
                        human(*bytes as i64)
                    ),
                    t().strong(),
                ),
                Line::from(""),
            ];
            for x in items.iter().take(8) {
                lines.push(say(format!("  • {}", x.what)));
            }
            if items.len() > 8 {
                lines.push(Line::styled(
                    format!("  ... and {} more", items.len() - 8),
                    t().muted(),
                ));
            }
            lines.push(Line::from(""));
            if *risky {
                lines.push(Line::styled(
                    "RISKY: these can lose data that cannot be recovered.",
                    t().crit().add_modifier(Modifier::BOLD),
                ));
                for c in cautions {
                    lines.push(Line::styled(format!("!! {c}"), t().crit()));
                }
                lines.push(Line::from(""));
                lines.push(keyline(
                    "D",
                    "apply (read the warnings above)   Esc cancel",
                    t().text(),
                ));
                modal(f, area, "Confirm: RISKY", lines, t().crit());
            } else {
                lines.push(keyline("y", "apply   Esc cancel", t().text()));
                modal(f, area, "Confirm", lines, t().warn());
            }
        }
        Overlay::ApplyProject { items, bytes } => {
            let mut lines = vec![
                Line::styled(
                    format!(
                        "Remove these folders, freeing about {}?",
                        human(*bytes as i64)
                    ),
                    t().strong(),
                ),
                Line::from(""),
            ];
            // Every folder when they fit; else one line per project; the
            // keys below always stay on screen.
            let room = usize::from(area.height.saturating_sub(10)).max(3);
            let mut list: Vec<(String, u64)> = items
                .iter()
                .map(|x| (format!("  • {}", x.what), x.frees))
                .collect();
            if list.len() > room {
                list = project_apply_lines(app, items);
            }
            if list.len() > room {
                let rest = list.split_off(room - 1);
                let bytes: u64 = rest.iter().map(|(_, b)| b).sum();
                list.push((
                    format!(
                        "  … and {} more projects ({})",
                        rest.len(),
                        human(bytes as i64)
                    ),
                    bytes,
                ));
            }
            let list = list.into_iter().map(|(l, _)| l);
            for l in list {
                lines.push(say(l));
            }
            lines.push(Line::from(""));
            lines.push(Line::styled(
                "They are rebuilt by the project's own tools (npm install, cargo build...).",
                t().muted(),
            ));
            lines.push(keyline("y", "remove   Esc cancel", t().text()));
            modal(f, area, "Confirm", lines, t().warn());
        }
        Overlay::Unprotect(p) => {
            modal(
                f,
                area,
                "Never-touch",
                vec![
                    Line::styled(format!("Take {p} off the never-touch list?"), t().strong()),
                    Line::styled(
                        "dux may then suggest and apply changes inside it again.",
                        t().muted(),
                    ),
                    Line::from(""),
                    keyline("y", "remove it from the list   Esc keep it", t().text()),
                ],
                t().warn(),
            );
        }
        Overlay::Help => modal(f, area, "Help", help_lines(app), t().border_focus()),
        Overlay::Info(e) => {
            let path = e.path.to_string_lossy();
            let users = crate::insight::users();
            let culprit = crate::attrib::culprit_for(&path)
                .map(|c| format!("{}: {}", c.label, c.fix))
                .unwrap_or_else(|| "-".into());
            let safety = if crate::protect::is_protected(&e.path) {
                "on (or inside) the never-touch list; n takes it off"
            } else {
                "not protected; n puts it on the never-touch list"
            };
            modal(
                f,
                area,
                "Info",
                vec![
                    Line::styled(crate::insight::clean_text(&path, 400), t().strong()),
                    Line::from(""),
                    kv("type", if e.is_dir { "folder" } else { "file" }),
                    kv("size", human(e.bytes as i64)),
                    kv("items", e.items.to_string()),
                    kv(
                        "changed",
                        format!(
                            "{} ago",
                            crate::insight::age_text(e.mtime, crate::util::now_secs())
                        ),
                    ),
                    kv(
                        "owner",
                        users
                            .get(&e.uid)
                            .cloned()
                            .unwrap_or_else(|| e.uid.to_string()),
                    ),
                    kv("known as", culprit),
                    kv("never-touch", safety),
                    Line::from(""),
                    Line::styled(
                        "This view is read-only; cleanup is in view 4. Any key closes.",
                        t().muted(),
                    ),
                ],
                t().border_focus(),
            );
        }
    }
}

/// A cleanup of many projects, one line each, biggest first:
/// "• name  3 folders  1.2 GiB  path".
fn project_apply_lines(app: &App, items: &[Item]) -> Vec<(String, u64)> {
    let mut per: Vec<(String, String, usize, u64)> = Vec::new();
    for x in items {
        let Action::RemoveTree { path } = &x.action else {
            continue;
        };
        let p = path.to_string_lossy();
        let owner = app
            .data
            .projects
            .iter()
            .filter(|q| p.starts_with(&format!("{}/", q.path)))
            .max_by_key(|q| q.path.len());
        let (name, root) = owner.map_or_else(
            || (p.to_string(), p.to_string()),
            |q| (q.name_or_dir(), q.path.clone()),
        );
        match per.iter_mut().find(|e| e.1 == root) {
            Some(e) => {
                e.2 += 1;
                e.3 += x.frees;
            }
            None => per.push((name, root, 1, x.frees)),
        }
    }
    per.sort_by_key(|e| std::cmp::Reverse(e.3));
    per.iter()
        .map(|(n, r, c, b)| {
            (
                format!(
                    "  • {n}  {c} folder{}  {}  {r}",
                    if *c == 1 { "" } else { "s" },
                    human(*b as i64)
                ),
                *b,
            )
        })
        .collect()
}

/// Keys while an overlay is open. Returns true if the key was consumed.
fn overlay_key(app: &mut App, code: KeyCode) -> bool {
    match std::mem::replace(&mut app.overlay, Overlay::None) {
        Overlay::None => return false,
        Overlay::Info(_) => {}
        Overlay::ApplyFixes { items, risky, .. } => {
            let go = (code == KeyCode::Char('D') && risky)
                || (matches!(code, KeyCode::Char('y') | KeyCode::Char('Y')) && !risky);
            if go {
                app.apply_items(items);
            } else {
                app.message = "Nothing applied.".into();
            }
        }
        Overlay::ApplyProject { items, .. } => {
            if matches!(code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                app.project_open = None;
                app.v.proj_picks.clear();
                app.apply_items(items);
            } else {
                app.message = "Nothing removed.".into();
            }
        }
        Overlay::Unprotect(p) => {
            if matches!(code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                app.unprotect(&p);
                // Project folders no longer covered go back to "keep".
                if let Some(pi) = app.project_open {
                    if let Some(proj) = app.data.projects.get(pi) {
                        for ((d, _), m) in
                            proj.artifact_dirs.iter().zip(app.project_marks.iter_mut())
                        {
                            if *m == Mark::Never && !crate::protect::covered(&app.protected, d) {
                                *m = Mark::Keep;
                            }
                        }
                    }
                }
            } else {
                app.message = format!("{p} stays on the never-touch list");
            }
        }
        Overlay::Help => {}
    }
    true
}

/// Keys on an open project page. Returns None when the key is not the
/// page's own (it then works as everywhere: digits, Tab, q...).
fn project_key(app: &mut App, code: KeyCode) -> Option<()> {
    let n = app.project_marks.len();
    let set = |app: &mut App, m: Mark| {
        if let Some(slot) = app.project_marks.get_mut(app.project_sel) {
            *slot = m;
        }
    };
    match code {
        KeyCode::Esc | KeyCode::Left | KeyCode::Backspace => app.project_open = None,
        KeyCode::Down | KeyCode::Char('j') => {
            app.project_sel = (app.project_sel + 1).min(n.saturating_sub(1))
        }
        KeyCode::Up | KeyCode::Char('k') => app.project_sel = app.project_sel.saturating_sub(1),
        KeyCode::Home | KeyCode::PageUp => app.project_sel = 0,
        KeyCode::End | KeyCode::PageDown => app.project_sel = n.saturating_sub(1),
        KeyCode::Char('x') => set(app, Mark::Remove),
        KeyCode::Char('u') => set(app, Mark::Keep),
        KeyCode::Char(' ') => {
            let m = match app.project_marks.get(app.project_sel) {
                Some(Mark::Keep) => Mark::Remove,
                Some(Mark::Remove) => Mark::Keep,
                _ => return Some(()),
            };
            set(app, m);
        }
        KeyCode::Char('n') => {
            let dir = app
                .project_open
                .and_then(|i| app.data.projects.get(i))
                .and_then(|p| p.artifact_dirs.get(app.project_sel))
                .map(|(d, _)| d.clone());
            if let Some(d) = dir {
                let n = crate::protect::normalize(&d);
                if app.protected.contains(&n) {
                    app.overlay = Overlay::Unprotect(n);
                } else if app.never_touch(&d) {
                    set(app, Mark::Never);
                }
            }
        }
        KeyCode::Char('a') => app
            .project_marks
            .iter_mut()
            .filter(|m| **m != Mark::Never)
            .for_each(|m| *m = Mark::Remove),
        KeyCode::Enter | KeyCode::Char('A') => {
            let items: Vec<Item> = app
                .project_open
                .and_then(|i| app.data.projects.get(i))
                .map(|p| {
                    p.artifact_dirs
                        .iter()
                        .zip(&app.project_marks)
                        .filter(|(_, m)| **m == Mark::Remove)
                        .map(|((d, b), _)| Item {
                            level: 4,
                            what: format!("remove {d}"),
                            action: Action::RemoveTree { path: d.into() },
                            frees: *b,
                            provenance: crate::cleanup::Provenance::Unprovenanced,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if items.is_empty() {
                app.message = "Mark folders with x first.".into();
            } else {
                let bytes = items.iter().map(|i| i.frees).sum();
                app.overlay = Overlay::ApplyProject { items, bytes };
            }
        }
        _ => return None,
    }
    Some(())
}

/// Keys inside the read-only cleaner explanation sub-view (T33).
/// Returns true only to quit the TUI (`q`). Never opens apply overlays or
/// changes picks: new cleaner plans are never applied from the TUI (C05/C10).
fn cleaner_view_key(app: &mut App, code: KeyCode) -> bool {
    let n = app.cleaners.len();
    let page = app.page.get().max(1);
    match code {
        KeyCode::Esc | KeyCode::Left | KeyCode::Backspace => app.cleaners_open = false,
        KeyCode::Down | KeyCode::Char('j') => {
            app.cleaners_sel = (app.cleaners_sel + 1).min(n.saturating_sub(1));
        }
        KeyCode::Up | KeyCode::Char('k') => app.cleaners_sel = app.cleaners_sel.saturating_sub(1),
        KeyCode::PageDown => {
            app.cleaners_sel = (app.cleaners_sel + page).min(n.saturating_sub(1));
        }
        KeyCode::PageUp => app.cleaners_sel = app.cleaners_sel.saturating_sub(page),
        KeyCode::Home => app.cleaners_sel = 0,
        KeyCode::End => app.cleaners_sel = n.saturating_sub(1),
        KeyCode::Char('q') => return true,
        _ => {}
    }
    false
}

/// Go to a screen: sub-pages (a Docker detail, a project page) close, so
/// coming back never lands on a stale one.
fn go(app: &mut App, screen: usize) {
    app.v.ddetail = None;
    app.project_open = None;
    app.tab = screen;
    if view_of(screen) == 2 {
        app.group = screen;
    }
}

fn switch_view(app: &mut App, v: usize) {
    if view_of(app.tab) == 2 {
        app.group = app.tab;
    }
    let to = match v {
        0 => BROWSE,
        1 => ACTIVITY,
        2 => app.group,
        3 => FIXES,
        _ => HISTORY,
    };
    go(app, to);
}

/// "Free space now" (F): Cleanup with every SAFE item picked and its
/// category open. Nothing runs until A and the confirmation.
fn free_space_now(app: &mut App) {
    go(app, FIXES);
    if app.loading && app.data.fixes.is_empty() {
        app.message = "Scanning; SAFE items are picked when the scan finishes.".into();
        return;
    }
    let safe = safe_fixes(app);
    app.picked = vec![false; app.data.fixes.len()];
    for &i in &safe {
        app.picked[i] = true;
        app.open_cats.insert(crate::fix::group(&app.data.fixes[i]));
    }
    app.sel[FIXES] = 0;
    let bytes: u64 = safe.iter().map(|&i| app.data.fixes[i].frees).sum();
    app.message = if safe.is_empty() {
        "Nothing SAFE to clean was found; see 1 Disk usage for what is big.".into()
    } else {
        format!(
            "{} SAFE items picked, {}. Press A to apply (asks first).",
            safe.len(),
            human(bytes as i64)
        )
    };
}

fn help_lines(app: &App) -> Vec<Line<'static>> {
    let this = match app.tab {
        _ if app.cleaners_open => "Cleaner explanations (read-only): ↑↓ move · Esc back",
        BROWSE => "Disk usage (read-only): Enter/→ open a folder · ←/Backspace/Esc up · d choose a disk · i info · n never-touch on/off · u update this folder's sizes",
        DISKS => "Choose a disk: Enter browses it · Esc or d back",
        OVERVIEW => "Usage by group: a card per group · Enter or a letter opens one: d Docker · p Projects · s Services · l Logs · g next · ←→↑↓ move",
        DOCKER if app.v.ddetail.is_some() => "Docker detail: t truncate log · x remove · Esc back",
        DOCKER if app.v.dsub == views::D_IMAGES => {
            "Docker Images: u remove ALL unused (asks) · Space pick/unpick an image · a pick all unused · c clear picks · A apply picked (asks) · x remove one · Enter details · ←→ pages · Esc overview"
        }
        DOCKER => "Docker: ←→ Overview/Stacks/Containers/Images/Volumes/Logs/Storage · Enter details · t truncate log · x remove · b prune build cache · Esc overview",
        LOGS => "Logs: Enter opens a group · t truncate · x remove rotated copies · v vacuum journal · Esc overview",
        PROJECTS if app.project_open.is_some() => "Project page: x mark remove · u keep · Space toggle · a all · n never-touch on/off · A or Enter apply (asks) · Esc back",
        PROJECTS => "Projects: rows marked folder hold several projects; Enter opens a folder or a project page · Space picks a project (or every project in a folder) · a pick all · c clear · A clean build output of the picked (asks first) · items under 1 MiB are folded · Esc overview",
        SERVICES => "Services: disk use of each running service (data folders and logs) · Esc overview",
        FIXES => "Cleanup: categories folded with totals · Enter opens one · Space picks an item, a category or its smaller items · s all SAFE · a all but RISKY · c clear · n never-touch on/off · A apply (asks first; RISKY needs D) · e cleaner explanations (read-only)",
        HISTORY => "History: every action dux took, newest first",
        _ => "Activity: disk I/O now and who is writing · f freeze · +/- refresh speed (default 5 s; [ui] refresh in dux.toml)",
    };
    let row = |k: &str, v: &str| {
        Line::from(vec![
            Span::styled(
                format!(" {k:<9}"),
                t().accent().add_modifier(Modifier::BOLD),
            ),
            Span::styled(v.to_string(), t().text()),
        ])
    };
    vec![
        Line::styled("This screen", t().strong()),
        Line::styled(this.to_string(), t().text()),
        Line::from(""),
        Line::styled("Everywhere", t().strong()),
        row("1-5 Tab", "views (Shift-Tab back)"),
        row("↑↓ j k", "move · PgUp/PgDn pages · Home/End"),
        row("Esc", "back from a sub-page"),
        row("F", "Free space now: Cleanup with every SAFE item picked"),
        row("R", "rescan everything"),
        row("? q", "help · quit"),
        row(
            "mouse",
            "click a view, a group, a row (again to open) or a key; the wheel moves",
        ),
        Line::from(""),
        Line::styled("Any key closes this.", t().muted()),
    ]
}

/// Returns true to quit.
fn key(app: &mut App, code: KeyCode, mods: KeyModifiers) -> bool {
    if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
        return true;
    }
    // A running or finished job owns the screen until it is closed.
    if let Some(job) = &app.v.job {
        if job.done() && matches!(code, KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q')) {
            app.v.job = None;
            app.message = "Rescanning after the cleanup...".into();
            app.reload_opts(true);
        }
        return false;
    }
    if overlay_key(app, code) {
        return false;
    }
    if app.cleaners_open {
        return cleaner_view_key(app, code);
    }
    // Letters only: F-keys are taken by many terminals and multiplexers
    // (spec UI-2).
    match code {
        KeyCode::Char('?') => {
            app.overlay = Overlay::Help;
            return false;
        }
        KeyCode::Char('R') => {
            app.message = "Rescanning...".into();
            app.reload_opts(true);
            return false;
        }
        KeyCode::Char('F') => {
            free_space_now(app);
            return false;
        }
        _ => {}
    }
    let on_project = app.tab == PROJECTS && app.project_open.is_some();
    if on_project && project_key(app, code).is_some() {
        return false;
    }
    // View 3: one letter opens a group; g goes to the next one.
    if view_of(app.tab) == 2 && !on_project {
        let to = match code {
            KeyCode::Char('g') => {
                let i = GROUPS.iter().position(|g| g.0 == app.tab).unwrap_or(0);
                Some(GROUPS[(i + 1) % GROUPS.len()].0)
            }
            KeyCode::Char(c) => GROUPS.iter().find(|g| g.2 == c).map(|g| g.0),
            KeyCode::Enter if app.tab == OVERVIEW => views::overview_rows(app)
                .get(app.sel[OVERVIEW])
                .map(|g| g.screen),
            KeyCode::Esc if app.tab != OVERVIEW && app.v.ddetail.is_none() => Some(OVERVIEW),
            _ => None,
        };
        if let Some(to) = to {
            go(app, to);
            return false;
        }
    }
    if !on_project && views::key(app, code) {
        return false;
    }
    let rows = app.rows();
    let t = app.tab;
    let page = app.page.get().max(1);
    match code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('f') if t == ACTIVITY => {
            app.frozen = !app.frozen;
            app.message = if app.frozen {
                "Frozen: the numbers stay as they are. f to continue.".into()
            } else {
                "Live again.".into()
            };
        }
        KeyCode::Char(c @ ('+' | '-')) if t == ACTIVITY => {
            let s = app.every.as_secs();
            let s = if c == '+' {
                (s + 1).min(60)
            } else {
                s.saturating_sub(1).max(1)
            };
            app.every = Duration::from_secs(s);
            app.message = format!("Activity refreshes every {s} s.");
        }
        KeyCode::Char(c @ '1'..='5') => switch_view(app, (c as usize) - ('1' as usize)),
        KeyCode::Tab => switch_view(app, (view_of(app.tab) + 1) % VIEWS.len()),
        KeyCode::BackTab => switch_view(app, (view_of(app.tab) + VIEWS.len() - 1) % VIEWS.len()),
        KeyCode::Right if t == OVERVIEW => {
            app.sel[t] = (app.sel[t] + 1).min(rows.saturating_sub(1))
        }
        KeyCode::Left if t == OVERVIEW => app.sel[t] = app.sel[t].saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            app.sel[t] = (app.sel[t] + 1).min(rows.saturating_sub(1))
        }
        KeyCode::Up | KeyCode::Char('k') => app.sel[t] = app.sel[t].saturating_sub(1),
        KeyCode::PageDown => {
            app.sel[t] = (app.sel[t] - app.sel[t] % page + page).min(rows.saturating_sub(1))
        }
        KeyCode::PageUp => app.sel[t] = (app.sel[t] - app.sel[t] % page).saturating_sub(page),
        KeyCode::Home => app.sel[t] = 0,
        KeyCode::End => app.sel[t] = rows.saturating_sub(1),
        KeyCode::Char('u') if t == BROWSE => app.rescan_here(),
        KeyCode::Char('d') if t == BROWSE => {
            app.sel[DISKS] = app
                .data
                .disks
                .iter()
                .position(|d| d.path == app.root)
                .unwrap_or(0);
            app.tab = DISKS;
        }
        KeyCode::Esc | KeyCode::Left | KeyCode::Backspace | KeyCode::Char('d') if t == DISKS => {
            app.tab = BROWSE
        }
        KeyCode::Enter if t == DISKS => {
            if let Some(d) = app.data.disks.get(app.sel[DISKS]).cloned() {
                app.root = d.path.clone();
                app.cwd = d.path;
                app.sel[BROWSE] = 0;
                app.tab = BROWSE;
                app.reload();
            }
        }
        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') if t == BROWSE => {
            if let Some(e) = app.selected_entry().filter(|e| e.is_dir).cloned() {
                app.cwd = e.path.to_string_lossy().into_owned();
                app.sel[BROWSE] = 0;
                app.list_dir();
            }
        }
        KeyCode::Left | KeyCode::Backspace | KeyCode::Esc | KeyCode::Char('h') if t == BROWSE => {
            if app.cwd != app.root && app.cwd != "/" {
                let child = app.cwd.rsplit('/').next().unwrap_or("").to_string();
                app.cwd = match app.cwd.rsplit_once('/') {
                    Some(("", _)) | None => "/".to_string(),
                    Some((p, _)) => p.to_string(),
                };
                app.list_dir();
                app.sel[BROWSE] = app
                    .entries
                    .iter()
                    .position(|e| e.name == child)
                    .unwrap_or(0);
            }
        }
        KeyCode::Char('i') if t == BROWSE => {
            if let Some(e) = app.selected_entry().cloned() {
                app.overlay = Overlay::Info(e);
            }
        }
        KeyCode::Char('N' | 'n') if t == BROWSE => {
            if let Some(e) = app.selected_entry().cloned() {
                match e.path.to_str() {
                    Some(p) => app.toggle_never_touch(p),
                    None => {
                        app.message =
                            "This name is not valid UTF-8; the never-touch list cannot store it."
                                .into()
                    }
                }
            }
        }
        KeyCode::Char(' ') if t == FIXES => {
            let rows_model = cleanup_rows(app);
            let sel = app.sel[FIXES];
            if let Some(r) = rows_model.get(sel) {
                // A category or the small-items row picks its SAFE and
                // CAUTION items; RISKY ones only one by one.
                let idx: Vec<usize> = row_fixes(app, r)
                    .into_iter()
                    .filter(|&i| pickable(app, i))
                    .filter(|&i| {
                        matches!(r, CRow::Item(_)) || app.data.fixes[i].safety != Safety::Risky
                    })
                    .collect();
                let all_on = !idx.is_empty()
                    && idx
                        .iter()
                        .all(|&i| app.picked.get(i).copied().unwrap_or(false));
                for i in idx {
                    if let Some(p) = app.picked.get_mut(i) {
                        *p = !all_on;
                    }
                }
                app.sel[FIXES] = (sel + 1).min(rows.saturating_sub(1));
            }
        }
        KeyCode::Enter if t == FIXES => {
            if let Some(CRow::Cat(c)) = cleanup_rows(app).get(app.sel[FIXES]).cloned() {
                if !app.open_cats.remove(c) {
                    app.open_cats.insert(c);
                }
            }
        }
        KeyCode::Char(c @ ('s' | 'a')) if t == FIXES => {
            let picks: Vec<bool> = app
                .data
                .fixes
                .iter()
                .map(|x| {
                    x.item.is_some()
                        && !app.fix_protected(x)
                        && if c == 's' {
                            x.safety == Safety::Safe
                        } else {
                            x.safety != Safety::Risky
                        }
                })
                .collect();
            app.picked = picks;
        }
        KeyCode::Char('c') if t == FIXES => app.picked.iter_mut().for_each(|p| *p = false),
        KeyCode::Char('e') if t == FIXES => app.open_cleaners_view(),
        KeyCode::Char('n') if t == FIXES => {
            let i = match cleanup_rows(app).get(app.sel[FIXES]) {
                Some(CRow::Item(i)) => *i,
                _ => usize::MAX,
            };
            match app.data.fixes.get(i).and_then(crate::fix::target_path) {
                Some(p) => {
                    app.toggle_never_touch(&p);
                    if let Some(x) = app.picked.get_mut(i) {
                        *x = false;
                    }
                }
                None => app.message = "This fix has no single path to protect.".into(),
            }
        }
        KeyCode::Char('!' | 'A') if t == FIXES && app.loading => {
            app.message = "Scanning; apply fixes when the scan finishes.".into();
        }
        KeyCode::Char('!' | 'A') if t == FIXES => {
            let (n, bytes, risky) = app.picked_total();
            if n == 0 {
                app.message = "Pick fixes first: Space, s (all SAFE) or a (all but RISKY).".into();
            } else {
                let items: Vec<Item> = app
                    .data
                    .fixes
                    .iter()
                    .enumerate()
                    .filter(|(i, x)| {
                        app.picked.get(*i).copied().unwrap_or(false) && !app.fix_protected(x)
                    })
                    .filter_map(|(_, x)| x.item.clone())
                    .collect();
                let cautions: Vec<String> = app
                    .data
                    .fixes
                    .iter()
                    .enumerate()
                    .filter(|(i, x)| {
                        app.picked.get(*i).copied().unwrap_or(false) && x.safety == Safety::Risky
                    })
                    .map(|(_, x)| format!("{}: {} Undo: {}", x.title, x.why, x.undo))
                    .collect();
                app.overlay = Overlay::ApplyFixes {
                    items,
                    bytes,
                    risky,
                    cautions,
                };
            }
        }
        _ => {}
    }
    false
}

/// The selection a list's clicks move.
fn list_sel(app: &mut App, list: List) -> &mut usize {
    match list {
        List::Screen(s) => &mut app.sel[s],
        List::Project => &mut app.project_sel,
        List::Cleaners => &mut app.cleaners_sel,
    }
}

/// Mouse (spec A11.6): click a view, a group, a key, a card or a row (a
/// second click on the selected row opens it); the wheel moves. Every
/// clickable area is recorded while drawing, so clicks always land on
/// what is shown. Returns true to quit.
fn mouse(app: &mut App, m: crossterm::event::MouseEvent) -> bool {
    use crossterm::event::{MouseButton, MouseEventKind};
    match m.kind {
        MouseEventKind::ScrollDown if !app.cleaners_open => {
            return key(app, KeyCode::Down, KeyModifiers::NONE);
        }
        MouseEventKind::ScrollUp if !app.cleaners_open => {
            return key(app, KeyCode::Up, KeyModifiers::NONE);
        }
        MouseEventKind::Down(MouseButton::Left) => {}
        _ => return false,
    }
    let (col, row) = (m.column, m.row);
    let Some((area, hit)) = app
        .hits
        .borrow()
        .iter()
        .rev()
        .find(|(r, _)| widgets::contains(*r, col, row))
        .cloned()
    else {
        return false;
    };
    let modal = !matches!(app.overlay, Overlay::None) || app.v.job.is_some();
    if let Hit::Key(c) = hit {
        return key(app, c, KeyModifiers::NONE);
    }
    if modal {
        return false;
    }
    if app.cleaners_open
        && !matches!(
            hit,
            Hit::Rows {
                list: List::Cleaners,
                ..
            }
        )
    {
        return false;
    }
    match hit {
        Hit::View(i) => switch_view(app, i),
        Hit::Group(s) => go(app, s),
        Hit::DSub(i) => {
            app.v.ddetail = None;
            views::set_dsub(app, i);
        }
        Hit::Banner => free_space_now(app),
        Hit::Card(i) => {
            if app.sel[OVERVIEW] == i {
                return key(app, KeyCode::Enter, KeyModifiers::NONE);
            }
            app.sel[OVERVIEW] = i;
        }
        Hit::Rows {
            list,
            offset,
            count,
        } => {
            if let Some(i) = widgets::row_index(area, offset, count, row) {
                let cur = *list_sel(app, list);
                let opens = !matches!(
                    list,
                    List::Screen(HISTORY | ACTIVITY | SERVICES) | List::Cleaners
                );
                if i == cur && opens {
                    return key(app, KeyCode::Enter, KeyModifiers::NONE);
                }
                *list_sel(app, list) = i;
            }
        }
        Hit::Key(_) => {}
    }
    false
}

pub fn run(root: &str) -> Result<()> {
    let mut app = App::new(root);
    app.reload();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(
            stdout(),
            crossterm::event::DisableMouseCapture,
            LeaveAlternateScreen
        );
        prev(info);
    }));
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
            let _ = execute!(
                stdout(),
                crossterm::event::DisableMouseCapture,
                LeaveAlternateScreen
            );
        }
    }
    let _guard = Guard;
    enable_raw_mode()?;
    execute!(
        stdout(),
        EnterAlternateScreen,
        crossterm::event::EnableMouseCapture
    )?;
    let mut term = Terminal::new(CrosstermBackend::new(stdout()))?;
    loop {
        app.poll();
        if let Some(j) = app.v.job.as_mut() {
            j.poll();
        }
        // Activity: every `every` (5 s by default; +/- change it), not while
        // frozen. The second sample comes after 1 s so rates show at once.
        let due = if app.samples < 2 {
            Duration::from_secs(1)
        } else {
            app.every
        };
        if app.tab == ACTIVITY && !app.frozen && app.last_sample.is_none_or(|t| t.elapsed() >= due)
        {
            app.live = app.sampler.sample();
            app.last_sample = Some(Instant::now());
            app.samples += 1;
        }
        term.draw(|f| draw(f, &mut app))?;
        if event::poll(Duration::from_millis(250))? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    if key(&mut app, k.code, k.modifiers) {
                        return Ok(());
                    }
                }
                Event::Mouse(m) if mouse(&mut app, m) => return Ok(()),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    /// Where a zone was drawn on the last frame.
    fn hit_rect(app: &App, h: &Hit) -> Rect {
        app.hits
            .borrow()
            .iter()
            .find(|(_, x)| x == h)
            .map(|(r, _)| *r)
            .unwrap_or_else(|| panic!("{h:?} not drawn: {:?}", app.hits.borrow()))
    }

    /// Where the data rows of a list were drawn on the last frame.
    fn rows_rect(app: &App, list: List) -> Rect {
        app.hits
            .borrow()
            .iter()
            .find(|(_, x)| matches!(x, Hit::Rows { list: l, .. } if *l == list))
            .map(|(r, _)| *r)
            .unwrap_or_else(|| panic!("rows of {list:?} not drawn"))
    }

    /// The text of the whole screen, one line per row.
    fn screen(term: &Terminal<TestBackend>) -> String {
        let buf = term.backend().buffer();
        let a = buf.area;
        let mut out = String::new();
        for y in 0..a.height {
            for x in 0..a.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn click(c: u16, r: u16) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: c,
            row: r,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn press(app: &mut App, c: KeyCode) -> bool {
        key(app, c, KeyModifiers::NONE)
    }

    /// A small host: folders and files, a project with build output, a
    /// rotated log, Docker with stacks, containers, images and volumes,
    /// services, live I/O, history and a disk at 92 %.
    fn fixture(tag: &str) -> (App, std::path::PathBuf) {
        let d = std::env::temp_dir().join(format!("dux-ui-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("shop/web/node_modules/x")).unwrap();
        std::fs::write(
            d.join("shop/web/package.json"),
            br#"{"name":"web","description":"shop front"}"#,
        )
        .unwrap();
        std::fs::write(d.join("shop/web/node_modules/x/a.js"), vec![1u8; 2 << 20]).unwrap();
        std::fs::create_dir_all(d.join("logs")).unwrap();
        std::fs::write(d.join("logs/a.log.1"), vec![1u8; 11 << 20]).unwrap();
        std::fs::write(d.join("logs/b.log"), vec![1u8; 11 << 20]).unwrap();
        for i in 0..60 {
            std::fs::write(d.join(format!("f{i:03}")), vec![1u8; 4096 * (i + 1)]).unwrap();
        }
        let root = d.to_string_lossy().into_owned();
        let mut app = App::new(&root);
        app.data = gather::gather_fresh(&root, 2, None);
        app.data.fixes.extend(golden_fixtures(&d));
        app.data.fixes.sort_by_key(|x| std::cmp::Reverse(x.frees));
        app.picked = vec![false; app.data.fixes.len()];
        app.data.disks = vec![
            gather::Disk {
                path: root.clone(),
                fstype: "ext4".into(),
                usage: crate::sentinel::Usage {
                    total: 100 << 30,
                    used: 92 << 30,
                    avail: 8 << 30,
                    inodes_total: 1000,
                    inodes_used: 10,
                    readonly: false,
                },
            },
            gather::Disk {
                path: "/boot".into(),
                fstype: "ext4".into(),
                usage: crate::sentinel::Usage {
                    total: 1 << 30,
                    used: 1 << 28,
                    avail: 3 << 28,
                    ..Default::default()
                },
            },
        ];
        app.data.services = (0..5)
            .map(|i| gather::ServiceUse {
                name: format!("svc{i}.service"),
                folders: vec![(format!("/var/lib/svc{i}"), 1 << (20 + i))],
                logs: 1 << 20,
                total: (1 << (20 + i)) + (1 << 20),
            })
            .collect();
        let mut r = crate::docker::Report::default();
        for i in 0..30 {
            r.containers.push(crate::docker::Container {
                runtime: "docker",
                name: format!("c{i}"),
                image: format!("img{}", i % 5),
                state: if i % 2 == 0 {
                    "running".into()
                } else {
                    "exited".into()
                },
                project: (i % 3 != 0).then(|| format!("stack{}", i % 4)),
                mounts: vec![format!("vol{}", i % 6)],
                writable: i as u64 * 1000,
                log_bytes: i as u64 * (1 << 20),
                log_path: format!("/nonexistent/c{i}.log"),
                ..Default::default()
            });
        }
        for i in 0..8 {
            r.images.push(crate::docker::Image {
                name: format!("img{i}"),
                id: format!("sha256:{i}"),
                unique: i * 100,
                runtime: "docker",
                ..Default::default()
            });
        }
        for i in 0..10 {
            r.volumes.push(crate::docker::Volume {
                name: format!("vol{i}"),
                size: i * 10,
                runtime: "docker",
                ..Default::default()
            });
        }
        r.on_disk.push(("/var/lib/docker/overlay2".into(), 5 << 30));
        app.data.docker = Some(r);
        app.live.disks = vec![crate::live::DiskIo {
            name: "sda".into(),
            read_bps: 1e6,
            write_bps: 2e6,
        }];
        app.live.writing = (0..12)
            .map(|i| crate::live::FileIo {
                path: format!("/var/log/app/very/long/path/to/file{i}.log"),
                pid: 100 + i,
                process: "app".into(),
                write_bps: 1000.0 * f64::from(i),
                size: 1 << 20,
                ..Default::default()
            })
            .collect();
        app.live.seconds = 1.0;
        app.v.history = (0..40)
            .map(|i| views::HistoryRow {
                t: crate::util::now_secs() - i * 60,
                ok: [Some(true), Some(false), None][i as usize % 3],
                what: format!("remove /tmp/thing{i}"),
                bytes: i << 20,
                note: String::new(),
            })
            .collect();
        app.v.history_at = Some(Instant::now());
        app.data.at = crate::util::now_secs();
        app.loading = false;
        app.list_dir();
        (app, d)
    }

    /// Every screen and sub-page, as (name, setup).
    fn every_screen(app: &mut App, i: usize) -> Option<&'static str> {
        app.overlay = Overlay::None;
        app.project_open = None;
        app.v.ddetail = None;
        app.cleaners_open = false;
        let name = match i {
            0 => {
                app.tab = BROWSE;
                "browse"
            }
            1 => {
                app.tab = DISKS;
                "disks"
            }
            2 => {
                app.tab = ACTIVITY;
                "activity"
            }
            3 => {
                app.tab = OVERVIEW;
                "overview"
            }
            4..=10 => {
                app.tab = DOCKER;
                app.v.dsub = i - 4;
                "docker"
            }
            11..=15 => {
                app.tab = DOCKER;
                app.v.dsub = i - 10;
                app.sel[DOCKER] = 0;
                let r = app.data.docker.clone().unwrap();
                app.v.ddetail = views::docker_key(&r, app.v.dsub, 0).map(|k| (app.v.dsub, k));
                "docker detail"
            }
            16 => {
                app.tab = PROJECTS;
                "projects"
            }
            17 => {
                app.tab = PROJECTS;
                app.open_project(0);
                "project page"
            }
            18 => {
                app.tab = SERVICES;
                "services"
            }
            19 => {
                app.tab = LOGS;
                "logs"
            }
            20 => {
                app.tab = FIXES;
                "cleanup"
            }
            21 => {
                app.tab = FIXES;
                app.cleaners_open = true;
                "cleaner explanations"
            }
            22 => {
                app.tab = HISTORY;
                "history"
            }
            23 => {
                app.tab = BROWSE;
                app.overlay = Overlay::Help;
                "help"
            }
            24 => {
                app.tab = FIXES;
                app.overlay = Overlay::ApplyFixes {
                    items: app
                        .data
                        .fixes
                        .iter()
                        .filter_map(|x| x.item.clone())
                        .collect(),
                    bytes: 1 << 30,
                    risky: true,
                    cautions: vec!["this cannot be undone".into()],
                };
                "risky confirm"
            }
            25 => {
                app.tab = PROJECTS;
                app.overlay = Overlay::ApplyProject {
                    items: app
                        .data
                        .fixes
                        .iter()
                        .filter_map(|x| x.item.clone())
                        .collect(),
                    bytes: 1 << 20,
                };
                "project confirm"
            }
            26 => {
                app.tab = BROWSE;
                app.overlay = Overlay::Unprotect("/srv/data".into());
                "unprotect"
            }
            27 => {
                app.tab = BROWSE;
                app.overlay = Overlay::Info(app.entries[0].clone());
                "info"
            }
            _ => return None,
        };
        Some(name)
    }

    #[test]
    fn every_screen_at_every_size_keeps_help_quit_and_scan_age() {
        let (mut app, d) = fixture("screens");
        for (w, h) in [
            (40u16, 10u16),
            (60, 15),
            (80, 24),
            (100, 30),
            (140, 45),
            (220, 60),
        ] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            for i in 0.. {
                let Some(name) = every_screen(&mut app, i) else {
                    break;
                };
                term.draw(|f| draw(f, &mut app)).unwrap();
                let text = screen(&term);
                if w < layout::MIN_W || h < layout::MIN_H {
                    assert!(
                        text.contains("need 60x15") || text.contains("Terminal too"),
                        "{name} {w}x{h}: {text}"
                    );
                    continue;
                }
                let first = text.lines().next().unwrap_or("");
                assert!(
                    first.contains("scanned") && first.contains("dux"),
                    "{name} {w}x{h}: scan age in the header: {first}"
                );
                if matches!(app.overlay, Overlay::None) {
                    let bar: String = text.lines().rev().take(2).collect::<Vec<_>>().join("\n");
                    assert!(
                        bar.contains(" q ") && bar.contains("Quit") && bar.contains(" ? "),
                        "{name} {w}x{h}: key bar {bar}"
                    );
                    assert!(text.contains('╭') && text.contains('╯'), "{name}: boxed");
                }
            }
        }
        // The job window at every size.
        app.overlay = Overlay::None;
        app.v.job = Some(views::Job::start(
            "test".into(),
            vec![Item {
                level: 1,
                what: "nothing".into(),
                action: Action::Remove {
                    path: d.join("no-such-file"),
                },
                frees: 1,
                provenance: crate::cleanup::Provenance::Unprovenanced,
            }],
            None,
        ));
        for (w, h) in [(60u16, 15u16), (80, 24), (220, 60)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            assert!(screen(&term).contains("test"));
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn too_small_says_what_it_needs() {
        let mut app = App::new("/nonexistent");
        app.loading = false;
        let mut term = Terminal::new(TestBackend::new(59, 20)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&term).contains("Terminal too small: need 60x15, have 59x20"));
        let mut term = Terminal::new(TestBackend::new(70, 14)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&term).contains("have 70x14"));
        for (w, h) in [(1, 1), (3, 2), (20, 3), (59, 4)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
        }
        // q still quits on the small screen.
        assert!(press(&mut app, KeyCode::Char('q')));
    }

    #[test]
    fn overview_is_a_card_per_group_in_a_responsive_grid() {
        let (mut app, d) = fixture("cards");
        app.tab = OVERVIEW;
        for (w, h, cols) in [
            (220u16, 60u16, 3usize),
            (120, 40, 2),
            (80, 40, 1),
            (80, 24, 1),
            (60, 15, 2),
        ] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let cards: Vec<Rect> = app
                .hits
                .borrow()
                .iter()
                .filter(|(_, h)| matches!(h, Hit::Card(_)))
                .map(|(r, _)| *r)
                .collect();
            assert_eq!(cards.len(), 4, "{w}x{h}: a card per group");
            let per_row = cards.iter().filter(|r| r.y == cards[0].y).count();
            assert_eq!(per_row, cols, "{w}x{h}: cards a row");
            let text = screen(&term);
            for g in ["d Docker", "p Projects", "s Services", "l Logs"] {
                assert!(text.contains(g), "{w}x{h}: {g} card: {text}");
            }
            if h >= 40 {
                assert!(text.contains("About these numbers"), "{text}");
                assert!(text.contains("of used"));
            }
        }
        // A click selects a card, a second click opens its group.
        let mut term = Terminal::new(TestBackend::new(140, 45)).unwrap();
        app.sel[OVERVIEW] = 0;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let second = hit_rect(&app, &Hit::Card(1));
        mouse(&mut app, click(second.x + 2, second.y + 2));
        assert_eq!(app.sel[OVERVIEW], 1);
        mouse(&mut app, click(second.x + 2, second.y + 2));
        assert_eq!(app.tab, views::overview_rows(&app)[1].screen);
        // Arrows move between cards; Esc goes back to the Overview.
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.tab, OVERVIEW);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.sel[OVERVIEW], 2);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.sel[OVERVIEW], 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn clicks_hit_the_right_row_after_scrolling_on_every_list() {
        let (mut app, d) = fixture("clicks");
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        // Disk usage: turn a page, click the fourth row of it.
        app.tab = BROWSE;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let page = app.page.get();
        press(&mut app, KeyCode::PageDown);
        term.draw(|f| draw(f, &mut app)).unwrap();
        let r = rows_rect(&app, List::Screen(BROWSE));
        mouse(&mut app, click(r.x + 5, r.y + 3));
        assert_eq!(app.sel[BROWSE], page + 3);
        // Cleanup has a detail pane under the list: clicks stay in the
        // table and a click on the pane selects nothing.
        app.tab = FIXES;
        for x in app
            .data
            .fixes
            .iter()
            .map(crate::fix::group)
            .collect::<Vec<_>>()
        {
            app.open_cats.insert(x);
        }
        term.draw(|f| draw(f, &mut app)).unwrap();
        let r = rows_rect(&app, List::Screen(FIXES));
        let n = cleanup_rows(&app).len();
        assert_eq!(
            usize::from(r.height),
            app.page.get(),
            "page is the real table"
        );
        let last = usize::from(r.height - 1).min(n - 1);
        mouse(&mut app, click(r.x + 5, r.y + last as u16));
        assert_eq!(app.sel[FIXES], last);
        mouse(&mut app, click(r.x + 5, r.y + r.height + 3));
        assert_eq!(
            app.sel[FIXES], last,
            "a click under the table selects nothing"
        );
        // Docker, Logs, Projects, Services, History and Activity rows.
        for (tab, list) in [
            (DOCKER, List::Screen(DOCKER)),
            (LOGS, List::Screen(LOGS)),
            (PROJECTS, List::Screen(PROJECTS)),
            (SERVICES, List::Screen(SERVICES)),
            (HISTORY, List::Screen(HISTORY)),
            (ACTIVITY, List::Screen(ACTIVITY)),
        ] {
            app.tab = tab;
            app.v.dsub = views::D_CONTAINERS;
            app.sel[tab] = 0;
            term.draw(|f| draw(f, &mut app)).unwrap();
            let r = rows_rect(&app, list);
            if app.rows() < 2 {
                continue;
            }
            mouse(&mut app, click(r.x + 1, r.y + 1));
            assert_eq!(app.sel[tab], 1, "screen {tab}");
        }
        // History scrolled to page 2.
        app.tab = HISTORY;
        term.draw(|f| draw(f, &mut app)).unwrap();
        press(&mut app, KeyCode::PageDown);
        term.draw(|f| draw(f, &mut app)).unwrap();
        let page = app.page.get();
        let r = rows_rect(&app, List::Screen(HISTORY));
        mouse(&mut app, click(r.x + 1, r.y + 2));
        assert_eq!(app.sel[HISTORY], page + 2);
        // The project page's own list.
        app.tab = PROJECTS;
        app.open_project(0);
        term.draw(|f| draw(f, &mut app)).unwrap();
        let r = rows_rect(&app, List::Project);
        mouse(&mut app, click(r.x + 1, r.y));
        assert_eq!(app.project_sel, 0);
        // The mouse wheel moves.
        app.project_open = None;
        app.tab = HISTORY;
        app.sel[HISTORY] = 0;
        mouse(
            &mut app,
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.sel[HISTORY], 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn key_bar_two_way_keys_have_two_zones_and_never_lose_help_or_quit() {
        let (mut app, d) = fixture("keybar");
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        app.tab = DOCKER;
        app.v.dsub = views::D_CONTAINERS;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let right = hit_rect(&app, &Hit::Key(KeyCode::Right));
        let left = hit_rect(&app, &Hit::Key(KeyCode::Left));
        assert!(left.x + left.width <= right.x, "{left:?} {right:?}");
        mouse(&mut app, click(right.x, right.y));
        assert_eq!(app.v.dsub, views::D_IMAGES);
        term.draw(|f| draw(f, &mut app)).unwrap();
        let left = hit_rect(&app, &Hit::Key(KeyCode::Left));
        mouse(&mut app, click(left.x, left.y));
        assert_eq!(app.v.dsub, views::D_CONTAINERS);
        // A click on a Docker page chip.
        let chip = hit_rect(&app, &Hit::DSub(views::D_VOLUMES));
        mouse(&mut app, click(chip.x + 1, chip.y));
        assert_eq!(app.v.dsub, views::D_VOLUMES);
        app.tab = ACTIVITY;
        app.every = Duration::from_secs(5);
        term.draw(|f| draw(f, &mut app)).unwrap();
        let minus = hit_rect(&app, &Hit::Key(KeyCode::Char('-')));
        mouse(&mut app, click(minus.x, minus.y));
        assert_eq!(app.every.as_secs(), 4);
        let plus = hit_rect(&app, &Hit::Key(KeyCode::Char('+')));
        mouse(&mut app, click(plus.x, plus.y));
        assert_eq!(app.every.as_secs(), 5);
        // Every screen, narrow and one line: ?, q and the main action stay.
        for i in 0.. {
            if every_screen(&mut app, i).is_none() {
                break;
            }
            app.overlay = Overlay::None;
            let items = keybar(&app);
            let lines = layout_keys(&items, 60, 1);
            let shown: Vec<&str> = lines.iter().flatten().map(|(k, _)| k.key).collect();
            assert!(
                shown.contains(&"?") && shown.contains(&"q"),
                "{i}: {shown:?}"
            );
            for k in items.iter().filter(|k| k.keep) {
                assert!(shown.contains(&k.key), "{i}: main key {} kept", k.key);
            }
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn free_space_now_banner_picks_safe_items_and_still_asks() {
        let (mut app, d) = fixture("free");
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        app.tab = BROWSE;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let text = screen(&term);
        assert!(text.contains("Free space now"), "{text}");
        assert!(text.contains("92% full"), "{text}");
        assert!(text.contains("SAFE cleanup can free 133 MiB"), "{text}");
        assert!(keybar(&app).iter().any(|k| k.key == "F"));
        // A click on the banner (or F) goes to Cleanup with SAFE picked.
        let b = hit_rect(&app, &Hit::Banner);
        mouse(&mut app, click(b.x + 3, b.y + 1));
        assert_eq!(app.tab, FIXES);
        let safe: Vec<bool> = app
            .data
            .fixes
            .iter()
            .map(|x| x.item.is_some() && x.safety == Safety::Safe)
            .collect();
        assert_eq!(app.picked, safe);
        assert!(app.picked.iter().any(|p| *p));
        assert!(matches!(app.overlay, Overlay::None), "nothing runs yet");
        press(&mut app, KeyCode::Char('A'));
        assert!(matches!(
            app.overlay,
            Overlay::ApplyFixes { risky: false, .. }
        ));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.message, "Nothing applied.");
        // Under 90 % there is no banner.
        app.tab = BROWSE;
        app.data.disks[0].usage.used = 50 << 30;
        app.data.disks[0].usage.avail = 50 << 30;
        term.draw(|f| draw(f, &mut app)).unwrap();
        assert!(!screen(&term).contains("Free space now"));
        assert!(!keybar(&app).iter().any(|k| k.key == "F"));
        // F works anyway, and while scanning it says so.
        app.data.fixes.clear();
        app.loading = true;
        press(&mut app, KeyCode::Char('F'));
        assert!(app.message.contains("Scanning"), "{}", app.message);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn sub_pages_let_global_keys_through_and_esc_goes_back() {
        let (mut app, d) = fixture("subpages");
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        // A Docker detail page: q, digits and Tab work; Esc goes back.
        app.tab = DOCKER;
        app.v.dsub = views::D_CONTAINERS;
        app.sel[DOCKER] = 0;
        press(&mut app, KeyCode::Enter);
        assert!(app.v.ddetail.is_some());
        term.draw(|f| draw(f, &mut app)).unwrap();
        press(&mut app, KeyCode::Char('j'));
        assert!(app.v.ddetail.is_some(), "j does not close it");
        press(&mut app, KeyCode::Char('1'));
        assert_eq!(app.tab, BROWSE);
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(app.tab, DOCKER);
        assert!(
            app.v.ddetail.is_none(),
            "a view change closes the detail page"
        );
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.tab, FIXES);
        app.tab = DOCKER;
        press(&mut app, KeyCode::Enter);
        assert!(
            press(&mut app, KeyCode::Char('q')),
            "q quits from a detail page"
        );
        press(&mut app, KeyCode::Esc);
        assert!(app.v.ddetail.is_none());
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.tab, OVERVIEW, "Esc on a group goes to the Overview");
        // The project page: j/k move, x/u mark, digits leave it.
        app.tab = PROJECTS;
        app.open_project(0);
        app.project_marks = vec![Mark::Keep; 3];
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.project_sel, 2);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.project_sel, 1, "k moves up");
        assert_eq!(app.project_marks[1], Mark::Keep, "k is not Keep");
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(app.project_marks[1], Mark::Remove);
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(app.project_marks[1], Mark::Keep);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.project_marks[1], Mark::Remove);
        press(&mut app, KeyCode::Char('r'));
        assert!(!app.message.starts_with("Rescanning"), "r is not rescan");
        term.draw(|f| draw(f, &mut app)).unwrap();
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.tab, ACTIVITY);
        assert!(app.project_open.is_none());
        // Disks: Esc back to Disk usage.
        app.tab = BROWSE;
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(app.tab, DISKS);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.tab, BROWSE);
        // Logs: x removes rotated copies (asks), r does nothing.
        app.tab = LOGS;
        app.sel[LOGS] = 0;
        press(&mut app, KeyCode::Char('r'));
        assert!(matches!(app.overlay, Overlay::None));
        let rotated = app.data.logs.iter().position(|l| l.rotated);
        if rotated.is_some() {
            for i in 0..app.rows() {
                app.sel[LOGS] = i;
                press(&mut app, KeyCode::Char('x'));
                if !matches!(app.overlay, Overlay::None) {
                    break;
                }
            }
            assert!(matches!(app.overlay, Overlay::ApplyFixes { .. }));
            press(&mut app, KeyCode::Esc);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn selections_are_clamped_when_lists_shrink() {
        let (mut app, d) = fixture("clamp");
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        app.tab = FIXES;
        app.sel[FIXES] = 999;
        app.sel[DOCKER] = 999;
        app.v.dsub = views::D_CONTAINERS;
        term.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.sel[FIXES], cleanup_rows(&app).len() - 1);
        // New Docker data with fewer containers.
        if let Some(r) = app.data.docker.as_mut() {
            r.containers.truncate(3);
        }
        app.tab = DOCKER;
        term.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.sel[DOCKER], 2);
        app.clamp_all();
        for s in 0..SCREENS {
            assert!(app.sel[s] <= app.rows_of(s).saturating_sub(1), "screen {s}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn browse_detail_and_header_follow_the_breakpoints() {
        let (mut app, d) = fixture("bp");
        app.tab = BROWSE;
        let mut wide = Terminal::new(TestBackend::new(160, 40)).unwrap();
        wide.draw(|f| draw(f, &mut app)).unwrap();
        let rows = rows_rect(&app, List::Screen(BROWSE));
        assert!(rows.width < 120, "wide: the detail panel is on the right");
        let text = screen(&wide);
        assert!(text.contains("Selected") && text.contains("1 Disk usage"));
        let mut medium = Terminal::new(TestBackend::new(120, 40)).unwrap();
        medium.draw(|f| draw(f, &mut app)).unwrap();
        let rows = rows_rect(&app, List::Screen(BROWSE));
        assert!(rows.width > 110, "medium: detail under the list");
        assert!(screen(&medium).contains("Selected"));
        let mut narrow = Terminal::new(TestBackend::new(70, 24)).unwrap();
        narrow.draw(|f| draw(f, &mut app)).unwrap();
        let text = screen(&narrow);
        assert!(
            text.contains("1 Disk") && !text.contains("1 Disk usage"),
            "short labels"
        );
        let head = text.lines().find(|l| l.contains("share")).unwrap_or("");
        assert!(
            !head.contains("items"),
            "narrow drops the items column: {text}"
        );
        assert!(head.contains("age") && head.contains("name"), "{head}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Text captures of every screen, dialog and the Free space banner on
    /// fixture data, for looking at the layout: `cargo test -- --ignored
    /// write_ui_captures` writes them under target/ui-captures/testbackend.
    #[test]
    #[ignore]
    fn write_ui_captures() {
        let (mut app, d) = fixture("captures");
        let out =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ui-captures/testbackend");
        std::fs::create_dir_all(&out).unwrap();
        for (w, h) in [(80u16, 24u16), (120, 40), (200, 55)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            for i in 0.. {
                let Some(name) = every_screen(&mut app, i) else {
                    break;
                };
                term.draw(|f| draw(f, &mut app)).unwrap();
                let file = out.join(format!("{w}x{h}-{i:02}-{}.txt", name.replace(' ', "-")));
                std::fs::write(file, screen(&term)).unwrap();
            }
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn browse_projects_and_fixes_work_end_to_end() {
        let d = std::env::temp_dir().join(format!("dux-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("shop/web/node_modules/x")).unwrap();
        std::fs::write(
            d.join("shop/web/package.json"),
            br#"{"name":"web","description":"shop front"}"#,
        )
        .unwrap();
        std::fs::write(d.join("shop/web/node_modules/x/a.js"), vec![1u8; 2 << 20]).unwrap();
        std::fs::create_dir_all(d.join("logs")).unwrap();
        // Logs under 10 MiB are not collected by the report walk.
        std::fs::write(d.join("logs/a.log.1"), vec![1u8; 11 << 20]).unwrap();
        std::fs::write(d.join("big.bin"), vec![1u8; 16 << 20]).unwrap();
        let root = d.to_string_lossy().into_owned();
        let mut app = App::new(&root);
        app.data = gather::gather_fresh(&root, 2, None);
        app.loading = false;
        app.picked = vec![false; app.data.fixes.len()];
        app.list_dir();
        let names: Vec<&str> = app.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names[0], "big.bin",
            "files and folders, biggest first: {names:?}"
        );
        assert!(names.contains(&"shop") && names.contains(&"logs"));
        let mut term = Terminal::new(TestBackend::new(140, 45)).unwrap();
        for tab in 0..SCREENS {
            app.tab = tab;
            term.draw(|f| draw(f, &mut app)).unwrap();
        }
        app.tab = BROWSE;
        app.sel[BROWSE] = app.entries.iter().position(|e| e.name == "shop").unwrap();
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.cwd.ends_with("/shop"));
        key(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(app.cwd, root);
        assert_eq!(
            app.selected_entry().map(|e| e.name.as_str()),
            Some("shop"),
            "back to the folder we came from"
        );
        key(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::Info(_)));
        term.draw(|f| draw(f, &mut app)).unwrap();
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::None));
        app.tab = PROJECTS;
        assert_eq!(app.data.projects.len(), 1);
        // A lone project is its own row (folders hold two or more).
        app.sel[PROJECTS] = 0;
        assert_eq!(app.rows(), 1);
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.project_open.is_some());
        key(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(app.project_marks[0], Mark::Remove);
        term.draw(|f| draw(f, &mut app)).unwrap();
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::ApplyProject { .. }));
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.message, "Nothing removed.");
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.project_open.is_none());
        app.tab = FIXES;
        // Folded: one row per category; Enter opens the first one.
        let cats = cleanup_rows(&app)
            .iter()
            .filter(|r| matches!(r, CRow::Cat(_)))
            .count();
        assert_eq!(cleanup_rows(&app).len(), cats, "all folded at first");
        app.sel[FIXES] = 0;
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(cleanup_rows(&app).len() > cats, "Enter opens a category");
        term.draw(|f| draw(f, &mut app)).unwrap();
        key(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
        assert!(app.picked_total().0 >= 1);
        key(&mut app, KeyCode::Char('A'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::ApplyFixes { .. }));
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.message, "Nothing applied.");
        // View 1 is read-only: no delete key any more.
        app.tab = BROWSE;
        key(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
        assert!(
            matches!(app.overlay, Overlay::None),
            "no delete in Disk usage"
        );
        assert!(key(&mut app, KeyCode::Char('q'), KeyModifiers::NONE));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn five_views_key_bar_pages_mouse_and_never_touch_undo() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let d = std::env::temp_dir().join(format!("dux-ui-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..120 {
            std::fs::write(d.join(format!("f{i:03}")), vec![1u8; 4096 * (i + 1)]).unwrap();
        }
        let root = d.to_string_lossy().into_owned();
        let mut app = App::new(&root);
        app.loading = false;
        app.list_dir();
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        // Digits pick the five views; 3 remembers the group.
        for (k, want) in [
            ('2', ACTIVITY),
            ('3', OVERVIEW),
            ('4', FIXES),
            ('5', HISTORY),
            ('1', BROWSE),
        ] {
            key(&mut app, KeyCode::Char(k), KeyModifiers::NONE);
            assert_eq!(app.tab, want, "key {k}");
        }
        // View 3: a letter opens each group, g goes to the next one.
        app.tab = OVERVIEW;
        for (k, want) in [
            ('d', DOCKER),
            ('l', LOGS),
            ('s', SERVICES),
            ('o', OVERVIEW),
            ('p', PROJECTS),
        ] {
            key(&mut app, KeyCode::Char(k), KeyModifiers::NONE);
            assert_eq!(app.tab, want, "key {k}");
            term.draw(|f| draw(f, &mut app)).unwrap();
        }
        key(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
        assert_eq!(app.tab, SERVICES, "g goes to the next group");
        key(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('3'), KeyModifiers::NONE);
        assert_eq!(app.tab, SERVICES, "view 3 remembers the group");
        // Enter on the Overview opens the group of that row.
        app.tab = OVERVIEW;
        app.sel[OVERVIEW] = 0;
        let first = views::overview_rows(&app)[0].screen;
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.tab, first);
        // No F-key anywhere on the key bar; every label is a key that works.
        for t in 0..SCREENS {
            app.tab = t;
            for k in keybar(&app) {
                let k = k.key;
                assert!(
                    !k.starts_with('F') || k.len() == 1,
                    "F-key {k} on screen {t}"
                );
                assert!(keybar_code(k).is_some() || k == "?", "label {k}");
            }
        }
        // ? opens help, R rescans, q quits.
        app.tab = BROWSE;
        key(&mut app, KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::Help));
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // Pages: one screen of rows, PgDn turns a page.
        app.tab = BROWSE;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let page = app.page.get();
        assert!(page > 5 && page < 30, "{page}");
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.sel[BROWSE], page);
        term.draw(|f| draw(f, &mut app)).unwrap();
        assert!(page_text(&app).contains("page 2/"), "{}", page_text(&app));
        // Biggest first, always.
        assert!(app.entries.windows(2).all(|w| w[0].bytes >= w[1].bytes));
        // Mouse: clicks land on what was drawn (zones recorded while drawing).
        let click = |c, r| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: c,
            row: r,
            modifiers: KeyModifiers::NONE,
        };
        // A click on a group of the group line opens it.
        app.tab = OVERVIEW;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let g = hit_rect(&app, &Hit::Group(DOCKER));
        mouse(&mut app, click(g.x + 1, g.y));
        assert_eq!(app.tab, DOCKER, "click on the Docker group");
        term.draw(|f| draw(f, &mut app)).unwrap();
        let q = hit_rect(&app, &Hit::Key(KeyCode::Char('?')));
        mouse(&mut app, click(q.x + 1, q.y));
        assert!(matches!(app.overlay, Overlay::Help));
        term.draw(|f| draw(f, &mut app)).unwrap();
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        term.draw(|f| draw(f, &mut app)).unwrap();
        let v4 = hit_rect(&app, &Hit::View(3));
        mouse(&mut app, click(v4.x + 1, v4.y));
        assert_eq!(app.tab, FIXES, "click on view 4");
        term.draw(|f| draw(f, &mut app)).unwrap();
        let v1 = hit_rect(&app, &Hit::View(0));
        mouse(&mut app, click(v1.x, v1.y));
        assert_eq!(app.tab, BROWSE);
        term.draw(|f| draw(f, &mut app)).unwrap();
        let rows = rows_rect(&app, List::Screen(BROWSE));
        mouse(&mut app, click(rows.x + 3, rows.y + 2));
        assert_eq!(
            app.sel[BROWSE] % page,
            2,
            "click selects the third row of the page"
        );
        // Never-touch undo asks first and is bound to the path shown.
        let target = app
            .selected_entry()
            .unwrap()
            .path
            .to_string_lossy()
            .into_owned();
        app.protected = vec![crate::protect::normalize(&target)];
        key(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert!(
            matches!(&app.overlay, Overlay::Unprotect(p) if *p == crate::protect::normalize(&target))
        );
        app.entries.reverse(); // a rescan re-sorting under the prompt
        term.draw(|f| draw(f, &mut app)).unwrap();
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.message.contains("stays on the never-touch list"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn every_view_renders_at_every_size_with_huge_and_odd_data() {
        use std::os::unix::ffi::OsStrExt;
        let d = std::env::temp_dir().join(format!("dux-ui-sizes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("many")).unwrap();
        for i in 0..1500 {
            std::fs::write(d.join(format!("many/f{i:04}")), b"x").unwrap();
        }
        // Names that are not valid UTF-8, with control characters.
        let bad = std::ffi::OsStr::from_bytes(b"bad\xff\xfename\n\x1b[31mred");
        std::fs::write(d.join("many").join(bad), b"y").unwrap();
        std::fs::create_dir_all(d.join("p/node_modules/x")).unwrap();
        std::fs::write(
            d.join("p/package.json"),
            br#"{"name":"\u001b[2Jevil\nname"}"#,
        )
        .unwrap();
        let root = d.to_string_lossy().into_owned();
        let mut app = App::new(&root);
        app.data = gather::gather_fresh(&root, 2, None);
        let mut r = crate::docker::Report::default();
        for i in 0..1000 {
            r.containers.push(crate::docker::Container {
                runtime: if i % 3 == 0 { "podman" } else { "docker" },
                name: format!("c{i}-{}", "x".repeat(i % 50)),
                image: format!("img{}", i % 40),
                state: if i % 2 == 0 {
                    "running".into()
                } else {
                    "exited".into()
                },
                project: (i % 5 != 0).then(|| format!("stack{}", i % 17)),
                mounts: vec![format!("vol{}…", i % 30)],
                writable: i as u64 * 1000,
                log_bytes: i as u64 * 7000,
                ..Default::default()
            });
        }
        for i in 0..40 {
            r.images.push(crate::docker::Image {
                name: format!("img{i}"),
                unique: i * 100,
                ..Default::default()
            });
        }
        for i in 0..300 {
            r.volumes.push(crate::docker::Volume {
                name: format!("vol{i}-{}", "y".repeat(60)),
                size: i * 10,
                ..Default::default()
            });
        }
        r.on_disk.push(("/var/lib/docker/overlay2".into(), 5));
        app.data.docker = Some(r);
        app.loading = false;
        app.picked = vec![false; app.data.fixes.len()];
        app.cwd = d.join("many").to_string_lossy().into_owned();
        app.list_dir();
        assert!(app.entries.len() >= 1500);
        let sizes = [
            (1u16, 1u16),
            (2, 2),
            (10, 3),
            (20, 5),
            (40, 10),
            (60, 15),
            (80, 24),
            (100, 30),
            (132, 43),
            (200, 60),
            (250, 80),
            (300, 4),
            (5, 100),
        ];
        for (w, h) in sizes {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            for tab in 0..SCREENS {
                app.tab = tab;
                for sub in 0..views::DSUB.len() {
                    app.v.dsub = sub;
                    app.sel[DOCKER] = 999;
                    term.draw(|f| draw(f, &mut app)).unwrap();
                    if tab != DOCKER {
                        break;
                    }
                }
            }
            // Overlays and the job window at this size.
            app.tab = BROWSE;
            app.sel[BROWSE] = 0;
            for o in 0..4 {
                app.overlay = match o {
                    0 => Overlay::Info(app.entries[0].clone()),
                    1 => Overlay::Unprotect("/x".repeat(300)),
                    2 => Overlay::Help,
                    _ => Overlay::ApplyFixes {
                        items: vec![
                            Item {
                                level: 1,
                                what: "w".repeat(500),
                                action: Action::Run {
                                    program: "true".into(),
                                    args: vec![]
                                },
                                frees: 1,
                                provenance: crate::cleanup::Provenance::Unprovenanced,
                            };
                            30
                        ],
                        bytes: 1,
                        risky: true,
                        cautions: vec!["c".repeat(800)],
                    },
                };
                term.draw(|f| draw(f, &mut app)).unwrap();
            }
            app.overlay = Overlay::None;
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn golden_fixtures(root: &std::path::Path) -> Vec<crate::fix::Suggestion> {
        use crate::cleanup::Provenance;
        use crate::fix::Safety;
        let rm = |name: &str, bytes: u64| {
            let p = root.join(name);
            Item {
                level: 4,
                what: format!("remove {}", p.display()),
                action: Action::Remove { path: p.clone() },
                frees: bytes,
                provenance: Provenance::Unprovenanced,
            }
        };
        let s1_item = Item {
            level: 3,
            what: "apt package cache clean".into(),
            action: Action::Run {
                program: "apt-get".into(),
                args: vec!["clean".into()],
            },
            frees: 100 << 20,
            provenance: Provenance::Unprovenanced,
        };
        vec![
            crate::fix::Suggestion {
                safety: Safety::Safe,
                title: s1_item.what.clone(),
                why: "Deletes downloaded package files that are already installed.".into(),
                undo: "Downloaded again automatically when needed.".into(),
                frees: s1_item.frees,
                item: Some(s1_item),
                manual: None,
                category: None,
            },
            {
                let x = rm("old.log.1", 20 << 20);
                crate::fix::Suggestion {
                    safety: Safety::Safe,
                    title: x.what.clone(),
                    why: "old log".into(),
                    undo: "keep backup".into(),
                    frees: x.frees,
                    item: Some(x),
                    manual: None,
                    category: Some("Logs"),
                }
            },
            {
                let x = rm("small1.log.1", 2 << 20);
                crate::fix::Suggestion {
                    safety: Safety::Safe,
                    title: x.what.clone(),
                    why: "small1".into(),
                    undo: "none".into(),
                    frees: x.frees,
                    item: Some(x),
                    manual: None,
                    category: Some("Logs"),
                }
            },
            {
                let x = rm("small2.log.1", 1 << 20);
                crate::fix::Suggestion {
                    safety: Safety::Caution,
                    title: x.what.clone(),
                    why: "small2".into(),
                    undo: "none".into(),
                    frees: x.frees,
                    item: Some(x),
                    manual: None,
                    category: Some("Logs"),
                }
            },
        ]
    }

    #[test]
    fn golden_legacy_fix_ui_totals_analyze_and_fixes_api_unchanged() {
        let d = std::env::temp_dir().join(format!("dux-golden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let fixes = golden_fixtures(&d);
        for f in &fixes {
            if let Some(it) = &f.item {
                if let Action::Remove { path } = &it.action {
                    std::fs::write(path, vec![1u8; 64]).unwrap();
                }
            }
        }
        // /api/v1/fixes data source and `dux fix` JSON share `fixes_json`.
        let fj = crate::api::fixes_json(&fixes);
        let arr = fj.as_array().unwrap();
        assert_eq!(arr.len(), 4);
        // Sorted by frees descending: 100MiB, 20MiB, 2MiB, 1MiB.
        assert_eq!(arr[0]["frees"], 100 << 20);
        assert_eq!(arr[0]["safety"], "SAFE");
        assert_eq!(arr[0]["group"], "Packages");
        assert_eq!(arr[0]["applicable"], true);
        assert_eq!(arr[0]["never_touch"], false);
        assert_eq!(arr[3]["frees"], 1 << 20);
        assert_eq!(arr[3]["safety"], "CAUTION");
        // Exact golden keys on every row (contract must not gain/lose keys).
        let expected_keys: std::collections::BTreeSet<&str> = [
            "safety",
            "group",
            "title",
            "why",
            "undo",
            "frees",
            "applicable",
            "never_touch",
            "manual",
        ]
        .into_iter()
        .collect();
        for row in arr {
            let got_keys: std::collections::BTreeSet<&str> = row
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(got_keys, expected_keys);
        }
        let serialized = serde_json::to_string(&fj).unwrap();
        let reserialized: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(serde_json::to_string(&reserialized).unwrap(), serialized);

        // UI totals and folded rows (A6.25) are unchanged by cleaner view.
        let root_s = d.to_string_lossy().into_owned();
        let mut app = App::new(&root_s);
        app.loading = false;
        app.data.fixes = fixes.clone();
        app.picked = vec![true, true, false, true];
        app.tab = FIXES;
        let pt_before = app.picked_total();
        assert_eq!(pt_before, (3, (100 << 20) + (20 << 20) + (1 << 20), false));
        let cats_before: Vec<&'static str> = cleanup_rows(&app)
            .iter()
            .filter_map(|r| match r {
                CRow::Cat(c) => Some(*c),
                _ => None,
            })
            .collect();
        assert!(cats_before.contains(&"Packages") && cats_before.contains(&"Logs"));
        // Open Logs and Packages categories -> 2 small items in Logs fold into CRow::Small.
        app.open_cats.insert("Logs");
        app.open_cats.insert("Packages");
        let rows_open = cleanup_rows(&app);
        assert!(rows_open
            .iter()
            .any(|r| matches!(r, CRow::Small(c) if *c == "Logs")));
        let small_idx = rows_open
            .iter()
            .position(|r| matches!(r, CRow::Small(_)))
            .unwrap();
        assert_eq!(row_fixes(&app, &rows_open[small_idx]).len(), 2);

        // Cleaner explanation view never mutates picks, totals, overlay or fixes.
        app.cleaners_open = true;
        app.cleaners = vec![{
            let mut p = crate::cleaners::preview::InstancePlan::blank(
                "builtin.cargo-downloads",
                crate::cleaners::schema::OriginKind::Builtin,
                d.join("cache"),
            );
            p.status = crate::cleaners::preview::Status::Eligible;
            p.reason = None;
            p.summary = "Cargo cache".into();
            p.recovery = "Re-downloads".into();
            p
        }];
        for code in [
            KeyCode::Char(' '),
            KeyCode::Char('s'),
            KeyCode::Char('a'),
            KeyCode::Char('c'),
            KeyCode::Char('x'),
            KeyCode::Enter,
            KeyCode::Char('y'),
            KeyCode::Char('D'),
            KeyCode::Delete,
        ] {
            assert!(!key(&mut app, code, KeyModifiers::NONE));
            assert!(app.cleaners_open);
        }
        assert_eq!(app.picked_total(), pt_before);
        assert_eq!(app.picked, vec![true, true, false, true]);
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.data.fixes.len(), fixes.len());

        let mut term = Terminal::new(TestBackend::new(130, 45)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..45 {
            for x in 0..130 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("Cleaner explanations"),
            "cleaner title drawn: {screen}"
        );
        assert!(screen.contains("builtin.cargo-downloads"));

        // Read-only mouse handler cannot switch views or mutate while open.
        let m = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 2,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert!(!mouse(&mut app, m));
        assert_eq!(app.tab, FIXES);

        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.cleaners_open);
        assert_eq!(app.picked_total(), pt_before);
        assert_eq!(cleanup_rows(&app).len(), rows_open.len());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn golden_analyze_schema_and_cleanup_contract_unchanged() {
        let g = crate::gather::Gathered {
            at: 1_800_000_000,
            fixes: vec![crate::fix::suggestion(
                Safety::Safe,
                "apt cache".into(),
                "clean package cache",
                "re-downloads",
                4096,
                Some(Item {
                    level: 3,
                    what: "apt cache".into(),
                    action: Action::Run {
                        program: "apt-get".into(),
                        args: vec!["clean".into()],
                    },
                    frees: 4096,
                    provenance: crate::cleanup::Provenance::Unprovenanced,
                }),
                None,
            )],
            ..Default::default()
        };
        let opts = crate::api::AnalyzeOpts {
            folders: 10,
            inode_folders: 10,
            files: 5,
        };
        let v = crate::api::analyze_json(&g, "/", &opts);
        assert_eq!(v["schema"], "dux.analyze/1");
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["source"], "walk");
        assert_eq!(v["cleanup"], crate::api::fixes_json(&g.fixes));
        let expected_top: std::collections::BTreeSet<&str> = [
            "schema",
            "version",
            "path",
            "generated_at",
            "source",
            "snapshot_at",
            "snapshot_age_seconds",
            "disks",
            "walk",
            "total_bytes",
            "folders",
            "inode_folders",
            "files",
            "owners",
            "deleted_open",
            "space_users",
            "cleanup",
            "errors",
        ]
        .into_iter()
        .collect();
        let got_top: std::collections::BTreeSet<&str> =
            v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            got_top, expected_top,
            "dux.analyze/1 top-level keys unchanged"
        );
    }
}
