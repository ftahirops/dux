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
    widgets::{Block, Borders, Clear, Paragraph, Row, Table, TableState, Tabs, Wrap},
};
use std::io::stdout;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) mod views;

/// The five views (spec UI-1).
const VIEWS: [&str; 5] = [
    "1 Disk usage",
    "2 Activity",
    "3 Usage by group",
    "4 Cleanup",
    "5 History",
];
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
    /// Activity refresh interval and freeze (F6 / f).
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
    page: std::cell::Cell<usize>,
    /// Where the top bar, list and key bar were drawn, for mouse clicks.
    areas: std::cell::Cell<(Rect, Rect, Rect)>,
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
            page: std::cell::Cell::new(20),
            areas: std::cell::Cell::new(Default::default()),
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
    /// walk now when `fresh` (F5, after a cleanup).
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
                    None => format!("{f}: nothing to patch; try F5 for a full rescan"),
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
        match self.tab {
            BROWSE => self.entries.len(),
            DISKS => self.data.disks.len(),
            ACTIVITY => self.live.writing.len(),
            SERVICES => self.data.services.len(),
            DOCKER | LOGS | PROJECTS | HISTORY | OVERVIEW => views::rows(self),
            _ => cleanup_rows(self).len(),
        }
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

fn bar(frac: f64, width: usize) -> String {
    let n = (frac.clamp(0.0, 1.0) * width as f64).round() as usize;
    format!("{}{}", "#".repeat(n), " ".repeat(width - n))
}

fn color(s: Safety) -> Color {
    match s {
        Safety::Safe => Color::Green,
        Safety::Caution => Color::Yellow,
        Safety::Risky => Color::Red,
    }
}

fn hdr(cells: &[&str]) -> Row<'static> {
    Row::new(cells.iter().map(|c| c.to_string()).collect::<Vec<_>>()).style(
        Style::default()
            .add_modifier(Modifier::BOLD)
            .fg(Color::Cyan),
    )
}

fn hl() -> Style {
    Style::default()
        .bg(Color::Blue)
        .fg(Color::White)
        .add_modifier(Modifier::BOLD)
}

fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);
    let rootpct = app
        .data
        .disks
        .iter()
        .find(|d| d.path == app.root)
        .or_else(|| app.data.disks.iter().find(|d| d.path == "/"))
        .map(|d| d.usage.used_pct())
        .unwrap_or(0.0);
    f.render_widget(
        Tabs::new(VIEWS.to_vec())
            .select(view_of(app.tab))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" dux · {} · {:.1}% used ", app.root, rootpct)),
            )
            .highlight_style(
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        chunks[0],
    );
    // Views 1 and 3 have a selector line on top of their list.
    let mut body = chunks[1];
    let view = view_of(app.tab);
    if (view == 0 || view == 2) && body.height > 3 {
        let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(body);
        let line = if view == 0 {
            disk_line(app)
        } else {
            group_line(app)
        };
        f.render_widget(Paragraph::new(line), parts[0]);
        body = parts[1];
    }
    app.areas.set((chunks[0], body, chunks[3]));
    // One page of rows per screen (spec A11.5): the list never scrolls by
    // a line, it turns pages.
    let page = usize::from(body.height.saturating_sub(3)).max(1);
    app.page.set(page);
    let sel = app.sel[app.tab].min(app.rows().saturating_sub(1));
    let mut state = TableState::default();
    state.select(Some(sel));
    *state.offset_mut() = sel - sel % page;
    // With cached results every view shows at once; only a first-ever
    // start waits for the scan.
    let needs_walk = (matches!(app.tab, LOGS | PROJECTS | FIXES | SERVICES | OVERVIEW)
        && app.cached_at.is_none()
        && app.data.fixes.is_empty()
        && app.data.logs.is_empty())
        || (app.tab == DOCKER && app.data.docker.is_none());
    if app.loading && needs_walk {
        f.render_widget(
            Paragraph::new(format!(
                "Scanning {} ... {} entries so far. This view needs the fresh scan.\nDisk usage, Activity, Docker and History work already.",
                app.root,
                app.progress.load(Ordering::Relaxed)
            ))
            .block(Block::default().borders(Borders::ALL)),
            body,
        );
    } else if app.cleaners_open {
        draw_cleaners_explain(f, app, body);
    } else {
        match app.tab {
            BROWSE => draw_browse(f, app, body, &mut state),
            DISKS => draw_disks(f, app, body, &mut state),
            ACTIVITY => draw_activity(f, app, body, &mut state),
            DOCKER => views::draw_docker(f, app, body, &mut state),
            LOGS => views::draw_logs(f, app, body, &mut state),
            PROJECTS => match app.project_open {
                Some(i) => draw_project(f, app, i, body),
                None => views::draw_projects(f, app, body, &mut state),
            },
            SERVICES => draw_services(f, app, body, &mut state),
            OVERVIEW => views::draw_overview(f, app, body, &mut state),
            HISTORY => views::draw_history(f, app, body, &mut state),
            _ => draw_fixes(f, app, body, &mut state),
        }
    }
    draw_status(f, app, chunks[2]);
    draw_keybar(f, app, chunks[3]);
    draw_overlay(f, app, area);
    if let Some(job) = &app.v.job {
        views::draw_job(f, job, area);
    }
}

/// "Disks: [/ 59%]  /data 81%  ...  F2 choose"
fn disk_line(app: &App) -> Line<'static> {
    let mut spans = vec![Span::raw(" Disks: ")];
    for d in app
        .data
        .disks
        .iter()
        .filter(|d| crate::attrib::walkable(&d.fstype))
        .take(12)
    {
        let pct = d.usage.used_pct();
        let c = if pct >= 95.0 {
            Color::Red
        } else if pct >= 85.0 {
            Color::Yellow
        } else {
            Color::Green
        };
        let txt = format!(" {} {pct:.0}% ", d.path);
        spans.push(if d.path == app.root {
            Span::styled(txt, Style::default().fg(Color::Black).bg(c))
        } else {
            Span::styled(txt, Style::default().fg(c))
        });
    }
    spans.push(Span::styled(
        "  d choose",
        Style::default().fg(Color::DarkGray),
    ));
    Line::from(spans)
}

/// The parts of the group line: (screen, text). "o Overview  d Docker 13.2 GiB ..."
fn group_parts(app: &App) -> Vec<(usize, String)> {
    let sizes = views::overview_rows(app);
    GROUPS
        .iter()
        .map(|&(scr, name, k)| {
            let size = sizes
                .iter()
                .find(|g| g.screen == scr)
                .map(|g| format!(" {}", human(g.bytes as i64)))
                .unwrap_or_default();
            (scr, format!(" {k} {name}{size} "))
        })
        .collect()
}

fn group_line(app: &App) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (scr, txt) in group_parts(app) {
        let (k, rest) = txt.split_at(2);
        let on = scr == app.tab;
        let base = if on {
            Style::default().fg(Color::Black).bg(Color::Cyan)
        } else {
            Style::default()
        };
        spans.push(Span::styled(
            k.to_string(),
            base.add_modifier(Modifier::BOLD)
                .fg(if on { Color::Black } else { Color::Yellow }),
        ));
        spans.push(Span::styled(rest.to_string(), base));
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
}

/// Which page of how many, for the status line.
fn page_text(app: &App) -> String {
    let rows = app.rows();
    let page = app.page.get().max(1);
    if rows <= page {
        return String::new();
    }
    let sel = app.sel[app.tab].min(rows.saturating_sub(1));
    format!(" page {}/{} ", sel / page + 1, rows.div_ceil(page))
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = Vec::new();
    if !app.message.is_empty() {
        spans.push(Span::styled(
            format!(" {} ", app.message),
            Style::default().fg(Color::Yellow),
        ));
    }
    let p = page_text(app);
    if !p.is_empty() {
        spans.push(Span::styled(p, Style::default().fg(Color::Cyan)));
    }
    if app.loading {
        let from = app
            .cached_at
            .or(app.snapshot_at)
            .map(|t| {
                format!(
                    "showing results from {} ago (read-only); ",
                    crate::insight::age_text(t, crate::util::now_secs())
                )
            })
            .unwrap_or_default();
        spans.push(Span::raw(format!(
            " {from}updating: {} entries scanned ",
            app.progress.load(Ordering::Relaxed)
        )));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The key bar of the current screen: (key, name). Letters only, no F-keys.
fn keybar(app: &App) -> Vec<(&'static str, &'static str)> {
    if app.cleaners_open {
        return vec![("Esc", "Back"), ("q", "Quit")];
    }
    let mut v = vec![("?", "Help")];
    match app.tab {
        BROWSE => v.extend([("d", "Disk"), ("i", "Info"), ("n", "Never-touch")]),
        DISKS => v.extend([("Enter", "Browse"), ("Esc", "Back")]),
        PROJECTS if app.project_open.is_some() => v.extend([
            ("r", "Remove"),
            ("k", "Keep"),
            ("n", "Never-touch"),
            ("Enter", "Apply"),
            ("Esc", "Back"),
        ]),
        OVERVIEW | PROJECTS => v.extend([("Enter", "Open")]),
        DOCKER if app.v.dsub == views::D_IMAGES && app.v.ddetail.is_none() => v.extend([
            ("Space", "Pick"),
            ("a", "All unused"),
            ("u", "Remove unused"),
            ("A", "Apply picked"),
            ("←→", "Pages"),
        ]),
        DOCKER => v.extend([
            ("←→", "Pages"),
            ("Enter", "Details"),
            ("t", "Truncate log"),
            ("x", "Remove"),
            ("b", "Build cache"),
        ]),
        LOGS => v.extend([
            ("Enter", "Open"),
            ("t", "Truncate"),
            ("r", "Remove rotated"),
            ("v", "Vacuum journal"),
        ]),
        ACTIVITY => v.extend([
            ("f", if app.frozen { "Unfreeze" } else { "Freeze" }),
            ("+/-", "Speed"),
        ]),
        FIXES => v.extend([
            ("Enter", "Open"),
            ("Space", "Pick"),
            ("s", "All SAFE"),
            ("a", "All but RISKY"),
            ("c", "Clear"),
            ("n", "Never-touch"),
            ("A", "Apply"),
        ]),
        _ => {}
    }
    v.extend([("R", "Rescan"), ("q", "Quit")]);
    v
}

/// The width of one key bar item: " k " then "name  ".
fn keybar_width(k: &str, name: &str) -> u16 {
    (k.chars().count() + name.chars().count() + 4) as u16
}

/// x ranges of the key bar items, for clicks.
fn keybar_hit(app: &App, x0: u16, col: u16) -> Option<&'static str> {
    let mut x = x0;
    for (k, name) in keybar(app) {
        let w = keybar_width(k, name);
        if col >= x && col < x + w {
            return Some(k);
        }
        x += w;
    }
    None
}

/// The key a key bar label stands for.
fn keybar_code(k: &str) -> Option<KeyCode> {
    Some(match k {
        "Enter" => KeyCode::Enter,
        "Esc" => KeyCode::Esc,
        "Space" => KeyCode::Char(' '),
        "←→" => KeyCode::Right,
        "+/-" => KeyCode::Char('+'),
        _ => {
            let mut c = k.chars();
            let first = c.next()?;
            if c.next().is_some() {
                return None;
            }
            KeyCode::Char(first)
        }
    })
}

fn draw_keybar(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = Vec::new();
    for (k, name) in keybar(app) {
        spans.push(Span::styled(
            format!(" {k} "),
            Style::default()
                .fg(Color::White)
                .bg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!("{name}  "),
            Style::default().fg(Color::Black).bg(Color::Cyan),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_services(f: &mut Frame, app: &App, body: Rect, state: &mut TableState) {
    let rows: Vec<Row> = app
        .data
        .services
        .iter()
        .map(|s| {
            let data: u64 = s.folders.iter().map(|(_, b)| b).sum();
            Row::new(vec![
                s.name.clone(),
                human(s.total as i64),
                human(data as i64),
                human(s.logs as i64),
                s.folders
                    .iter()
                    .map(|(p, _)| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ])
        })
        .collect();
    let total: u64 = app.data.services.iter().map(|s| s.total).sum();
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(28),
                Constraint::Length(11),
                Constraint::Length(11),
                Constraint::Length(11),
                Constraint::Min(10),
            ],
        )
        .header(hdr(&["service", "total", "data", "logs", "folders"]))
        .block(Block::default().borders(Borders::ALL).title(format!(
            " Services: {} running services use {} (data folders and logs){} ",
            app.data.services.len(),
            human(total as i64),
            match views::docker_in_services(app) {
                0 => String::new(),
                b => format!(
                    " · {} of it is Docker's data, also under Docker",
                    human(b as i64)
                ),
            }
        )))
        .row_highlight_style(hl()),
        body,
        state,
    );
}

fn draw_browse(f: &mut Frame, app: &App, body: Rect, state: &mut TableState) {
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
    // Build rows only for the visible window: a folder can hold a million
    // entries, and building them all on every frame made the UI crawl.
    let visible = app.page.get().max(1);
    let sel = app.sel[BROWSE].min(app.entries.len().saturating_sub(1));
    let start = sel - sel % visible;
    state.select((!app.entries.is_empty()).then_some(sel - start));
    *state.offset_mut() = 0;
    let rows: Vec<Row> = app
        .entries
        .iter()
        .skip(start)
        .take(visible)
        .map(|e| {
            let path = e.path.to_string_lossy();
            let never = crate::protect::covered(&app.protected, &path);
            let size = if e.is_dir && e.bytes == 0 && app.loading {
                "…".to_string()
            } else {
                human(e.bytes as i64)
            };
            let style = if never {
                Style::default().fg(Color::Magenta)
            } else if e.is_dir {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Row::new(vec![
                size,
                format!("[{}]", bar(e.bytes as f64 / biggest as f64, 12)),
                format!("{:>5.1}%", e.bytes as f64 * 100.0 / total as f64),
                if e.is_dir {
                    e.items.to_string()
                } else {
                    String::new()
                },
                crate::insight::age_text(e.mtime, now),
                format!(
                    "{}{}{}",
                    crate::insight::clean_text(&e.name, 200),
                    if e.is_dir { "/" } else { "" },
                    if never { "  [never touch]" } else { "" }
                ),
            ])
            .style(style)
        })
        .collect();
    let scan = if app.loading {
        format!(
            " · scanning {} entries…",
            app.progress.load(Ordering::Relaxed)
        )
    } else {
        String::new()
    };
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(11),
                Constraint::Length(14),
                Constraint::Length(7),
                Constraint::Length(9),
                Constraint::Length(5),
                Constraint::Min(20),
            ],
        )
        .header(hdr(&["size", "", "share", "items", "age", "name"]))
        .block(Block::default().borders(Borders::ALL).title(format!(
            " {}  {} in {} entries · biggest first · read-only{scan} ",
            app.cwd,
            human(sum as i64),
            app.entries.len()
        )))
        .row_highlight_style(hl()),
        body,
        state,
    );
}

fn draw_disks(f: &mut Frame, app: &App, body: Rect, state: &mut TableState) {
    let rows: Vec<Row> = app
        .data
        .disks
        .iter()
        .map(|d| {
            let p = d.usage.used_pct();
            let c = if p >= 95.0 {
                Color::Red
            } else if p >= 85.0 {
                Color::Yellow
            } else {
                Color::Green
            };
            Row::new(vec![
                d.path.clone(),
                d.fstype.clone(),
                human(d.usage.total as i64),
                human(d.usage.used as i64),
                human(d.usage.avail as i64),
                format!("[{}] {p:>5.1}%", bar(p / 100.0, 20)),
                d.usage
                    .inode_pct()
                    .map(|x| format!("{x:.1}%"))
                    .unwrap_or_else(|| "-".into()),
            ])
            .style(Style::default().fg(c))
        })
        .collect();
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Percentage(25),
                Constraint::Length(10),
                Constraint::Length(11),
                Constraint::Length(11),
                Constraint::Length(11),
                Constraint::Length(30),
                Constraint::Length(8),
            ],
        )
        .header(hdr(&[
            "mount", "type", "size", "used", "free", "use", "inodes",
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Disks (live) "),
        )
        .row_highlight_style(hl()),
        body,
        state,
    );
}

fn draw_project(f: &mut Frame, app: &App, i: usize, body: Rect) {
    let Some(p) = app.data.projects.get(i) else {
        return;
    };
    let now = crate::util::now_secs();
    let parts = Layout::vertical([Constraint::Length(9), Constraint::Min(5)]).split(body);
    let info = vec![
        Line::from(vec![Span::styled(p.name.clone(), Style::default().add_modifier(Modifier::BOLD).fg(Color::Cyan)), Span::raw(format!("   {}", p.type_label()))]),
        Line::from(if p.description.is_empty() { "(no description in the manifest)".to_string() } else { p.description.clone() }),
        Line::from(format!("path    {}", p.path)),
        Line::from(format!("git     branch {}   remote {}", p.branch.as_deref().unwrap_or("-"), p.remote.as_deref().unwrap_or("-"))),
        Line::from(format!("size    total {}   source {}   build output and caches {}   git history {}", human(p.total as i64), human(p.source() as i64), human(p.artifacts as i64), human(p.git as i64))),
        Line::from(format!("active  last change {} ago", crate::insight::age_text(p.last_activity, now))),
        Line::from("keys    r remove · k keep · n never touch · a mark all remove · Enter apply · Esc back").style(Style::default().fg(Color::DarkGray)),
    ];
    f.render_widget(
        Paragraph::new(info).block(Block::default().borders(Borders::ALL).title(" Project ")),
        parts[0],
    );
    let rows: Vec<Row> = p
        .artifact_dirs
        .iter()
        .enumerate()
        .map(|(k, (d, b))| {
            let (label, c) = match app.project_marks.get(k).copied().unwrap_or(Mark::Keep) {
                Mark::Remove => ("REMOVE", Color::Yellow),
                Mark::Keep => ("keep", Color::Gray),
                Mark::Never => ("NEVER TOUCH", Color::Magenta),
            };
            Row::new(vec![
                label.to_string(),
                human(*b as i64),
                d.strip_prefix(&p.path)
                    .unwrap_or(d)
                    .trim_start_matches('/')
                    .to_string(),
            ])
            .style(Style::default().fg(c))
        })
        .collect();
    let remove: u64 = p
        .artifact_dirs
        .iter()
        .zip(&app.project_marks)
        .filter(|(_, m)| **m == Mark::Remove)
        .map(|((_, b), _)| *b)
        .sum();
    let mut st = TableState::default();
    st.select(Some(app.project_sel));
    let title = if p.artifact_dirs.is_empty() {
        " No build output or cache folders in this project ".to_string()
    } else {
        format!(
            " Cleanable folders: {} marked for removal (rebuilt by the project's own tools) ",
            human(remove as i64)
        )
    };
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(13),
                Constraint::Length(11),
                Constraint::Min(20),
            ],
        )
        .header(hdr(&["action", "size", "build output / cache folder"]))
        .block(Block::default().borders(Borders::ALL).title(title))
        .row_highlight_style(hl()),
        parts[1],
        &mut st,
    );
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
    let parts = Layout::vertical([Constraint::Min(5), Constraint::Length(13)]).split(body);
    let rows: Vec<Row> = app
        .cleaners
        .iter()
        .map(|p| {
            let st_color = match p.status {
                crate::cleaners::preview::Status::Eligible => Color::Green,
                crate::cleaners::preview::Status::Blocked => Color::Yellow,
                crate::cleaners::preview::Status::Unavailable => Color::Gray,
                crate::cleaners::preview::Status::Invalid => Color::Red,
                crate::cleaners::preview::Status::Disabled => Color::Magenta,
            };
            let eb = p
                .eligible_bytes()
                .map(|b| human(b as i64))
                .unwrap_or_else(|| "?".into());
            Row::new(vec![
                p.status.as_str().to_string(),
                p.safety.as_str().to_string(),
                eb,
                format!(
                    "{} (uid {}){}",
                    clean_text_ui(&p.id),
                    p.owner_uid,
                    p.reason
                        .map(|r| format!(" [{}]", r.as_str()))
                        .unwrap_or_default()
                ),
            ])
            .style(Style::default().fg(st_color))
        })
        .collect();
    let mut st = TableState::default();
    let sel = app.cleaners_sel.min(app.cleaners.len().saturating_sub(1));
    st.select((!rows.is_empty()).then_some(sel));
    let title = if app.rx_cleaners.is_some() {
        " Cleaner explanations (refreshing…) "
    } else {
        " Cleaner explanations (read-only) "
    };
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(12),
                Constraint::Length(9),
                Constraint::Length(11),
                Constraint::Min(30),
            ],
        )
        .header(hdr(&[
            "status",
            "safety",
            "eligible",
            "rule (owner) [reason]",
        ]))
        .block(Block::default().borders(Borders::ALL).title(title))
        .row_highlight_style(hl()),
        parts[0],
        &mut st,
    );
    let detail = app
        .cleaners
        .get(sel)
        .map(crate::cleaners::preview::cleaner_explanation_text)
        .unwrap_or_else(|| {
            if app.rx_cleaners.is_some() {
                "Collecting cleaner plans in the background...".into()
            } else {
                "No cleaner plans to show (check [cleaners] enabled or run `dux cleaners list`)."
                    .into()
            }
        });
    f.render_widget(
        Paragraph::new(detail).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Explanation · recovery · exclusions (no apply from TUI) "),
        ),
        parts[1],
    );
}

fn clean_text_ui(s: &str) -> String {
    s.chars().flat_map(|c| c.escape_debug()).collect()
}

fn draw_fixes(f: &mut Frame, app: &App, body: Rect, state: &mut TableState) {
    let parts = Layout::vertical([Constraint::Min(5), Constraint::Length(5)]).split(body);
    let rows_model = cleanup_rows(app);
    let page = app.page.get().max(1);
    let sel = app.sel[FIXES].min(rows_model.len().saturating_sub(1));
    let start = sel - sel % page;
    state.select((!rows_model.is_empty()).then_some(sel - start));
    *state.offset_mut() = 0;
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
    let rows: Vec<Row> = rows_model
        .iter()
        .skip(start)
        .take(page)
        .map(|r| {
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
                    Row::new(vec![
                        mark_of(&idx).to_string(),
                        String::new(),
                        human(bytes as i64),
                        format!("{} {c} ({})", if open { "▾" } else { "▸" }, idx.len()),
                    ])
                    .style(
                        Style::default()
                            .add_modifier(Modifier::BOLD)
                            .fg(color(worst)),
                    )
                }
                CRow::Small(_) => Row::new(vec![
                    mark_of(&idx).to_string(),
                    String::new(),
                    human(bytes as i64),
                    format!("    {} smaller items (under 10 MiB each)", idx.len()),
                ])
                .style(Style::default().fg(Color::Gray)),
                CRow::Item(i) => {
                    let x = &app.data.fixes[*i];
                    let never = app.fix_protected(x);
                    let title = if never {
                        format!("[never touch] {}", x.title)
                    } else {
                        x.title.clone()
                    };
                    Row::new(vec![
                        mark_of(&idx).to_string(),
                        x.safety.label().to_string(),
                        human(x.frees as i64),
                        format!("    {title}"),
                    ])
                    .style(if never {
                        Style::default().fg(Color::Magenta)
                    } else {
                        Style::default().fg(color(x.safety))
                    })
                }
            }
        })
        .collect();
    let (n, b, _) = app.picked_total();
    let total: u64 = app
        .data
        .fixes
        .iter()
        .filter(|x| x.item.is_some() && !app.fix_protected(x))
        .map(|x| x.frees)
        .sum();
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(4),
                Constraint::Length(8),
                Constraint::Length(11),
                Constraint::Min(30),
            ],
        )
        .header(hdr(&["", "rating", "frees", "category / what"]))
        .block(Block::default().borders(Borders::ALL).title(format!(
            " Cleanup: up to {} · {n} picked, {} · Enter opens a category ",
            human(total as i64),
            human(b as i64)
        )))
        .row_highlight_style(hl()),
        parts[0],
        state,
    );
    let detail = match rows_model.get(sel) {
        Some(CRow::Item(i)) => app.data.fixes.get(*i).map(|x| {
            format!(
                "{}\nUndo: {}{}",
                x.why,
                x.undo,
                x.manual.as_ref().map(|m| format!("\nBy hand: {m}")).unwrap_or_default()
            )
        }),
        Some(CRow::Cat(c)) => Some(format!("{c}: Enter opens or closes it; Space picks every SAFE and CAUTION item in it (RISKY ones are picked one by one).")),
        Some(CRow::Small(c)) => Some(format!("Every {c} item under 10 MiB, picked together with Space.")),
        None => None,
    }
    .unwrap_or_default();
    f.render_widget(
        Paragraph::new(detail).wrap(Wrap { trim: true }).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" What it does "),
        ),
        parts[1],
    );
}

fn draw_activity(f: &mut Frame, app: &App, body: Rect, state: &mut TableState) {
    let l = &app.live;
    let rate = crate::live::rate_text;
    let rows4 = Layout::vertical([
        Constraint::Length(9),
        Constraint::Min(6),
        Constraint::Length(8),
        Constraint::Length(10),
    ])
    .split(body);
    let top = Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)])
        .split(rows4[0]);
    let (tr, tw) = l
        .disks
        .iter()
        .fold((0.0, 0.0), |a, x| (a.0 + x.read_bps, a.1 + x.write_bps));
    let drows: Vec<Row> = l
        .disks
        .iter()
        .map(|x| Row::new(vec![x.name.clone(), rate(x.read_bps), rate(x.write_bps)]))
        .collect();
    f.render_widget(
        Table::new(
            drows,
            [
                Constraint::Min(8),
                Constraint::Length(13),
                Constraint::Length(13),
            ],
        )
        .header(hdr(&["disk", "read", "write"]))
        .block(Block::default().borders(Borders::ALL).title(format!(
            " Disk I/O: read {} · write {} · {} ",
            rate(tr),
            rate(tw),
            if app.frozen {
                "FROZEN (f)".to_string()
            } else {
                format!("every {} s", app.every.as_secs())
            }
        ))),
        top[0],
    );
    let prows: Vec<Row> = l
        .procs
        .iter()
        .map(|p| {
            Row::new(vec![
                rate(p.write_bps),
                rate(p.read_bps),
                p.pid.to_string(),
                p.name.clone(),
                p.unit.clone(),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            prows,
            [
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(8),
                Constraint::Length(16),
                Constraint::Min(10),
            ],
        )
        .header(hdr(&[
            "writes",
            "reads",
            "pid",
            "process",
            "service / container",
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Who is writing and reading now "),
        ),
        top[1],
    );
    let mid = Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)])
        .split(rows4[1]);
    let wrows: Vec<Row> = l
        .writing
        .iter()
        .map(|x| {
            Row::new(vec![
                rate(x.write_bps),
                if x.growth_bps > 0.0 {
                    format!("+{}", rate(x.growth_bps))
                } else {
                    "-".into()
                },
                human(x.size as i64),
                format!("{} {}", x.pid, x.process),
                x.path.clone(),
            ])
        })
        .collect();
    f.render_stateful_widget(
        Table::new(
            wrows,
            [
                Constraint::Length(12),
                Constraint::Length(13),
                Constraint::Length(11),
                Constraint::Length(18),
                Constraint::Min(20),
            ],
        )
        .header(hdr(&[
            "write",
            "growth",
            "size",
            "pid process",
            "file being written",
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Writing now (↑↓ select for writer details) "),
        )
        .row_highlight_style(hl()),
        mid[0],
        state,
    );
    let rrows: Vec<Row> = l
        .reading
        .iter()
        .map(|x| {
            Row::new(vec![
                rate(x.read_bps),
                format!("{} {}", x.pid, x.process),
                x.path.clone(),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            rrows,
            [
                Constraint::Length(12),
                Constraint::Length(18),
                Constraint::Min(20),
            ],
        )
        .header(hdr(&["read", "pid process", "file being read"]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Reading now "),
        ),
        mid[1],
    );
    let detail: Vec<Line> = match l
        .writing
        .get(app.sel[ACTIVITY])
        .and_then(|w| crate::live::details(w.pid).map(|d| (w, d)))
    {
        Some((w, d)) => vec![
            Line::from(format!(
                "file    {}  ({}, writing {}, growing {})",
                w.path,
                human(w.size as i64),
                rate(w.write_bps),
                rate(w.growth_bps)
            )),
            Line::from(format!(
                "writer  pid {} {}  user {}  running {}  threads {}  memory {}",
                d.pid,
                d.name,
                d.user,
                crate::insight::age_text(
                    crate::util::now_secs() - d.running_secs as i64,
                    crate::util::now_secs()
                ),
                d.threads,
                human(d.rss_bytes as i64)
            )),
            Line::from(format!("command {}", d.cmdline)),
            Line::from(format!(
                "parent  pid {} {}   service/container {}   cwd {}",
                d.ppid,
                d.parent,
                if w.unit.is_empty() {
                    d.unit.clone()
                } else {
                    w.unit.clone()
                },
                d.cwd
            )),
            Line::from(format!("next    {}", crate::live::next_steps(&d)))
                .style(Style::default().fg(Color::Cyan)),
        ],
        None => vec![Line::from(if l.seconds == 0.0 {
            "Sampling... (refreshes every second)"
        } else {
            "No file is being written right now."
        })],
    };
    f.render_widget(
        Paragraph::new(detail).wrap(Wrap { trim: true }).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Writer details "),
        ),
        rows4[2],
    );
    let bot = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows4[3]);
    let grows: Vec<Row> = l
        .grown_minute
        .iter()
        .map(|(p, g, s)| Row::new(vec![format!("+{}", human(*g)), human(*s as i64), p.clone()]))
        .collect();
    f.render_widget(
        Table::new(
            grows,
            [
                Constraint::Length(12),
                Constraint::Length(11),
                Constraint::Min(20),
            ],
        )
        .header(hdr(&["grew", "size", "file"]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Growing now (last minute) "),
        ),
        bot[0],
    );
    let crows: Vec<Row> = app
        .changes
        .iter()
        .take(30)
        .map(|c| {
            let dl = c.delta();
            Row::new(vec![
                format!(
                    "{}{}",
                    if dl >= 0 { "+" } else { "-" },
                    crate::util::human_magnitude(dl)
                ),
                human(c.after as i64),
                c.path.clone(),
            ])
            .style(Style::default().fg(if dl >= 0 {
                Color::Yellow
            } else {
                Color::Green
            }))
        })
        .collect();
    let since = match app.changes_at {
        Some(t) => format!(
            " Biggest changes since the snapshot {} ago ",
            crate::util::ago(t)
        ),
        None if app.loading => " Biggest changes: scanning... ".to_string(),
        None => " Biggest changes: no sentinel snapshot yet ".to_string(),
    };
    f.render_widget(
        Table::new(
            crows,
            [
                Constraint::Length(12),
                Constraint::Length(11),
                Constraint::Min(20),
            ],
        )
        .header(hdr(&["change", "now", "folder"]))
        .block(Block::default().borders(Borders::ALL).title(since)),
        bot[1],
    );
}

/// A centred box tall enough for its wrapped text, so the key to press is
/// never cut off by a long path.
fn popup(f: &mut Frame, area: Rect, title: &str, text: String) {
    let w = area.width.min(100);
    let inner = usize::from(w.saturating_sub(2)).max(1);
    let lines: usize = text
        .lines()
        .map(|l| l.chars().count().div_ceil(inner).max(1))
        .sum();
    let height = u16::try_from(lines + 2)
        .unwrap_or(u16::MAX)
        .min(area.height);
    let r = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + area.height.saturating_sub(height) / 3,
        width: w,
        height,
    };
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(text).wrap(Wrap { trim: true }).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {title} ")),
        ),
        r,
    );
}

fn draw_overlay(f: &mut Frame, app: &App, area: Rect) {
    match &app.overlay {
        Overlay::None => {}
        Overlay::ApplyFixes {
            items,
            bytes,
            risky,
            cautions,
        } => {
            let list: String = items
                .iter()
                .take(8)
                .map(|x| format!("\n  - {}", x.what))
                .collect();
            let more = if items.len() > 8 {
                format!("\n  ... and {} more", items.len() - 8)
            } else {
                String::new()
            };
            let warn: String = cautions.iter().map(|c| format!("\n\n!! {c}")).collect();
            let t = if *risky {
                format!("Apply {} fixes, freeing about {}?{list}{more}\n\nRISKY: these can lose data that cannot be recovered.{warn}\n\nRead the warnings above. Press D to apply, Esc to cancel.", items.len(), human(*bytes as i64))
            } else {
                format!("Apply {} fixes, freeing about {}?{list}{more}\n\nPress y to apply, Esc to cancel.", items.len(), human(*bytes as i64))
            };
            popup(f, area, "Confirm", t);
        }
        Overlay::ApplyProject { items, bytes } => {
            let list: String = items.iter().map(|x| format!("\n  - {}", x.what)).collect();
            popup(f, area, "Confirm", format!("Remove these folders, freeing about {}?{list}\nThey are rebuilt by the project's own tools (npm install, cargo build...).\n\nPress y to remove, Esc to cancel.", human(*bytes as i64)));
        }
        Overlay::Unprotect(p) => {
            popup(
                f,
                area,
                "Never-touch",
                format!("Take {p} off the never-touch list?\ndux may then suggest and apply changes inside it again.\n\nPress y to remove it from the list, Esc to keep it."),
            );
        }
        Overlay::Help => popup(f, area, "Help", help_text(app)),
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
            popup(
                f,
                area,
                "Info",
                format!(
                    "{}\ntype      {}\nsize      {}\nitems     {}\nchanged   {} ago\nowner     {}\nknown as  {culprit}\nnever-touch {safety}\n\nThis view is read-only; cleanup is in view 4.\nany key to close",
                    crate::insight::clean_text(&path, 400),
                    if e.is_dir { "folder" } else { "file" },
                    human(e.bytes as i64),
                    e.items,
                    crate::insight::age_text(e.mtime, crate::util::now_secs()),
                    users.get(&e.uid).cloned().unwrap_or_else(|| e.uid.to_string())
                ),
            );
        }
    }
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

/// Keys on an open project page. Returns true to quit.
fn project_key(app: &mut App, code: KeyCode) -> bool {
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
        KeyCode::Up => app.project_sel = app.project_sel.saturating_sub(1),
        KeyCode::Char('r') => set(app, Mark::Remove),
        KeyCode::Char('k') => set(app, Mark::Keep),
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
        KeyCode::Enter => {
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
                app.message = "Mark folders with r first.".into();
            } else {
                let bytes = items.iter().map(|i| i.frees).sum();
                app.overlay = Overlay::ApplyProject { items, bytes };
            }
        }
        KeyCode::Char('q') => return true,
        _ => {}
    }
    false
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

fn switch_view(app: &mut App, v: usize) {
    if view_of(app.tab) == 2 {
        app.group = app.tab;
    }
    app.tab = match v {
        0 => BROWSE,
        1 => ACTIVITY,
        2 => app.group,
        3 => FIXES,
        _ => HISTORY,
    };
}

fn help_text(app: &App) -> String {
    let common = "1-5 or Tab: views · ↑↓ or j k move · PgUp/PgDn pages · R rescan · ? help · q quit\nMouse: click a view, a group, a row or a key; the wheel moves.";
    let this = match app.tab {
        BROWSE => "Disk usage (read-only): Enter/→ open a folder · ←/Backspace up · d choose a disk · i info · n never-touch on/off",
        DISKS => "Choose a disk: Enter browses it · Esc or d back",
        OVERVIEW => "Usage by group: every group's size side by side · Enter or a letter opens one: d Docker · p Projects · s Services · l Logs · g next",
        DOCKER if app.v.dsub == views::D_IMAGES && app.v.ddetail.is_none() => {
            "Docker Images: u remove ALL unused (asks) · Space pick/unpick an image · a pick all unused · c clear picks · A apply picked (asks) · x remove one · Enter details · ←→ tabs · Esc back"
        }
        DOCKER => "Docker: ←→ Overview/Stacks/Containers/Images/Volumes/Logs/Storage · Enter details · t truncate log · x remove · b prune build cache · o d p s l groups",
        LOGS => "Logs: Enter opens a group · t truncate · r remove rotated · v vacuum journal · o d p s l groups",
        PROJECTS if app.project_open.is_some() => "Project page: r remove · k keep · n never-touch on/off · a all · Enter apply · Esc back",
        PROJECTS => "Projects: Enter opens a place, then a project page · items under 1 MiB are folded · o d p s l groups",
        SERVICES => "Services: disk use of each running service (data folders and logs) · o d p s l groups",
        FIXES => "Cleanup: categories folded with totals · Enter opens one · Space picks an item, a category or its smaller items · s all SAFE · a all but RISKY · c clear · n never-touch on/off · A apply (asks first; RISKY needs D) · e cleaner explanations (read-only)",
        HISTORY => "History: every action dux took, newest first",
        _ => "Activity: disk I/O now and who is writing · f freeze · +/- refresh speed (default 5 s; [ui] refresh in dux.toml)",
    };
    format!("{this}\n\n{common}\n\nany key to close")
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
        _ => {}
    }
    if app.tab == PROJECTS && app.project_open.is_some() {
        return project_key(app, code);
    }
    // View 3: one letter opens a group; g goes to the next one.
    if view_of(app.tab) == 2 {
        let to = match code {
            KeyCode::Char('g') => {
                let i = GROUPS.iter().position(|g| g.0 == app.tab).unwrap_or(0);
                Some(GROUPS[(i + 1) % GROUPS.len()].0)
            }
            KeyCode::Char(c) => GROUPS.iter().find(|g| g.2 == c).map(|g| g.0),
            KeyCode::Enter if app.tab == OVERVIEW => views::overview_rows(app)
                .get(app.sel[OVERVIEW])
                .map(|g| g.screen),
            _ => None,
        };
        if let Some(to) = to {
            app.tab = to;
            app.group = to;
            return false;
        }
    }
    if views::key(app, code) {
        return false;
    }
    let rows = app.rows();
    let t = app.tab;
    let page = app.page.get().max(1);
    match code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('f' | 'F') if t == ACTIVITY => {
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
        KeyCode::Char('r') if t == BROWSE => {
            app.rescan_here();
        }
        KeyCode::Char('r') if t != BROWSE => {
            app.message = "Rescanning...".into();
            app.reload_opts(true);
        }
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
        KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') if t == BROWSE => {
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

/// Mouse (spec A11.6): click a view or a key, click a row to select it (a
/// second click opens it), the wheel moves. Returns true to quit.
fn mouse(app: &mut App, m: crossterm::event::MouseEvent) -> bool {
    if app.cleaners_open {
        return false;
    }
    use crossterm::event::{MouseButton, MouseEventKind};
    let (tabs, body, keys) = app.areas.get();
    let (col, row) = (m.column, m.row);
    match m.kind {
        MouseEventKind::ScrollDown => {
            return key(app, KeyCode::Down, KeyModifiers::NONE);
        }
        MouseEventKind::ScrollUp => {
            return key(app, KeyCode::Up, KeyModifiers::NONE);
        }
        MouseEventKind::Down(MouseButton::Left) => {}
        _ => return false,
    }
    if row == keys.y && keys.height > 0 {
        return match keybar_hit(app, keys.x, col) {
            Some("Enter") => key(app, KeyCode::Enter, KeyModifiers::NONE),
            Some("Esc") => key(app, KeyCode::Esc, KeyModifiers::NONE),
            Some(k) => match keybar_code(k) {
                Some(c) => key(app, c, KeyModifiers::NONE),
                None => false,
            },
            None => false,
        };
    }
    if !matches!(app.overlay, Overlay::None) || app.v.job.is_some() {
        return false;
    }
    // The group line of view 3 sits just above the body.
    if view_of(app.tab) == 2 && body.y > 0 && row == body.y - 1 {
        let mut x = body.x + 1;
        for (scr, txt) in group_parts(app) {
            let w = txt.chars().count() as u16;
            if col >= x && col < x + w {
                app.project_open = None;
                app.tab = scr;
                app.group = scr;
                return false;
            }
            x += w + 1;
        }
        return false;
    }
    if row == tabs.y + 1 {
        let mut x = tabs.x + 1;
        for (i, t) in VIEWS.iter().enumerate() {
            let w = t.chars().count() as u16 + 2;
            if col >= x && col < x + w {
                switch_view(app, i);
                return false;
            }
            x += w + 1;
        }
        return false;
    }
    // Rows of the simple lists: border, header, then one row per line.
    if matches!(app.tab, BROWSE | DISKS | FIXES | SERVICES)
        && row >= body.y + 2
        && row + 1 < body.y + body.height
    {
        let page = app.page.get().max(1);
        let sel = app.sel[app.tab];
        let i = sel - sel % page + usize::from(row - body.y - 2);
        if i < app.rows() {
            if i == sel && matches!(app.tab, BROWSE | DISKS) {
                return key(app, KeyCode::Enter, KeyModifiers::NONE);
            }
            app.sel[app.tab] = i;
        }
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
        // Places start folded: row 0 is the place, Enter opens it.
        app.sel[PROJECTS] = 0;
        assert_eq!(app.rows(), 1, "folded at first");
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.rows(), 2, "Enter opens the place");
        app.sel[PROJECTS] = 1;
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.project_open.is_some());
        key(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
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
            for (k, _) in keybar(&app) {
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
        // Mouse: a click on the key bar's ? opens help; a click on view 4.
        let (tabs, body, keys) = app.areas.get();
        let click = |c, r| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: c,
            row: r,
            modifiers: KeyModifiers::NONE,
        };
        // A click on a group of the group line opens it.
        app.tab = OVERVIEW;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let (_, gbody, _) = app.areas.get();
        let first_w = group_parts(&app)[0].1.chars().count() as u16;
        mouse(&mut app, click(gbody.x + 1 + first_w + 1 + 1, gbody.y - 1));
        assert_eq!(app.tab, DOCKER, "click on the Docker group");
        mouse(&mut app, click(keys.x + 1, keys.y));
        assert!(matches!(app.overlay, Overlay::Help));
        term.draw(|f| draw(f, &mut app)).unwrap();
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let x4 = tabs.x + 1 + VIEWS[..3].iter().map(|t| t.len() as u16 + 3).sum::<u16>();
        mouse(&mut app, click(x4 + 1, tabs.y + 1));
        assert_eq!(app.tab, FIXES, "click on view 4");
        mouse(&mut app, click(tabs.x + 2, tabs.y + 1));
        assert_eq!(app.tab, BROWSE);
        term.draw(|f| draw(f, &mut app)).unwrap();
        let (_, body2, _) = app.areas.get();
        assert_eq!(body, body2);
        mouse(&mut app, click(body.x + 3, body.y + 4));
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
