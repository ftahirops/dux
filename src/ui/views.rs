//! The organised views of `dux ui`: Docker (stacks, containers, images,
//! volumes, logs, storage, each with a detail page and actions), Logs grouped
//! by what they belong to, Projects grouped by location, the action runner
//! with live progress, and the History of every action dux took.

use super::{hdr, hl, App, Overlay, DOCKER, HISTORY, LOGS, OVERVIEW, PROJECTS, SERVICES};
use crate::cleanup::{Action, Item};
use crate::docker::{Report, Stack};
use crate::fix::Safety;
use crate::insight::{LogFile, LogKind, Project};
use crate::util::human;
use crossterm::event::KeyCode;
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Clear, Gauge, Paragraph, Row, Table, TableState, Tabs, Wrap},
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- state ----

/// Docker sub-views, switched with ← and →.
pub const DSUB: [&str; 7] = [
    "Overview",
    "Stacks",
    "Containers",
    "Images",
    "Volumes",
    "Logs",
    "Storage",
];
const D_OVERVIEW: usize = 0;
pub(crate) const D_STACKS: usize = 1;
pub(crate) const D_CONTAINERS: usize = 2;
pub(crate) const D_IMAGES: usize = 3;
pub(crate) const D_VOLUMES: usize = 4;
const D_LOGS: usize = 5;
pub(crate) const D_STORAGE: usize = 6;

#[derive(Default)]
pub struct State {
    pub dsub: usize,
    dsel: [usize; 7],
    /// An open Docker detail page: (sub-view, resource name). Keyed by name,
    /// never by row, so a rescan that re-sorts the list cannot retarget it.
    pub ddetail: Option<(usize, String)>,
    /// Picked image identities for bulk removal in Images (`runtime\tid\tname`),
    /// so untagged `<none>` images never collide with each other.
    pub img_picks: BTreeSet<String>,
    /// Expanded log groups and project groups (by key); everything starts
    /// folded with its total.
    log_open: BTreeSet<String>,
    proj_open: BTreeSet<String>,
    /// Opened "+N small" rows (by key).
    small_open: BTreeSet<String>,
    pub job: Option<Job>,
    /// "What's inside" a container's writable layer or a volume, by
    /// resource name, computed when its detail page opens.
    inside: BTreeMap<String, Result<Vec<(String, u64)>, String>>,
    history: Vec<HistoryRow>,
    history_at: Option<Instant>,
}

// ------------------------------------------------------------ the runner ---

#[derive(Clone, Debug)]
pub enum Step {
    Pending,
    Running,
    Done(i64),
    Failed(String),
}

/// A batch of actions running in the background, reporting each step.
pub struct Job {
    pub title: String,
    pub items: Vec<Item>,
    pub steps: Vec<Step>,
    rx: Receiver<(usize, Step)>,
    started: Instant,
    finished: Option<Instant>,
}

/// The filesystem an action frees space on, for measuring it.
fn fs_of(item: &Item, docker_root: Option<&str>) -> String {
    let p = match &item.action {
        Action::Remove { path }
        | Action::TailAndTruncate { path, .. }
        | Action::RemoveTree { path } => {
            // Measure on the folder: the path itself is gone afterwards.
            path.parent()
                .map(|d| d.to_path_buf())
                .unwrap_or_else(|| "/".into())
        }
        Action::RemoveFiles { paths } => paths
            .first()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| "/".into()),
        Action::Run { program, .. } => std::path::PathBuf::from(match program.as_str() {
            "docker" => docker_root.unwrap_or("/var/lib/docker"),
            "podman" => "/var/lib/containers",
            "journalctl" => "/var/log/journal",
            "apt-get" | "apt" => "/var/cache/apt",
            _ => "/",
        }),
    };
    let mut p = p.as_path();
    while !p.exists() {
        match p.parent() {
            Some(q) => p = q,
            None => break,
        }
    }
    p.to_string_lossy().into_owned()
}

/// Short bounded settle for the END of a job only (for audit totals). Never
/// waits 15 s per image: a busy filesystem's free space fluctuates from other
/// writers, so per-step settle loops used to burn 15 s after every image.
fn settle_once_with<F: Fn() -> u64>(avail_fn: F, before: u64, max_wait: Duration) -> i64 {
    let mut last = avail_fn() as i64 - before as i64;
    let start = Instant::now();
    let mut stable = 0u32;
    while start.elapsed() < max_wait && stable < 3 {
        std::thread::sleep(Duration::from_millis(150));
        let now = avail_fn() as i64 - before as i64;
        if now == last {
            stable += 1;
        } else {
            stable = 0;
            last = now;
        }
    }
    last
}

fn avail(fs: &str) -> u64 {
    crate::sentinel::statvfs(fs).map(|u| u.avail).unwrap_or(0)
}

impl Job {
    /// `docker_root` is Docker's data root, where Docker actions free space.
    pub fn start(title: String, items: Vec<Item>, docker_root: Option<String>) -> Job {
        let (tx, rx) = channel();
        let work = items.clone();
        let t = title.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            let (mut ok, mut failed) = (0u64, 0u64);
            let mut first_avail: BTreeMap<String, u64> = BTreeMap::new();
            for (i, item) in work.iter().enumerate() {
                let _ = tx.send((i, Step::Running));
                let fs = fs_of(item, docker_root.as_deref());
                let before = avail(&fs);
                first_avail.entry(fs.clone()).or_insert(before);
                let step = match crate::cleanup::apply(item) {
                    Ok(()) => {
                        // Immediate per-step update: finish as soon as the command
                        // returns (no settle sleep per item).
                        let got = avail(&fs) as i64 - before as i64;
                        ok += 1;
                        Step::Done(got)
                    }
                    Err(e) => {
                        failed += 1;
                        Step::Failed(format!("{e:#}"))
                    }
                };
                let _ = tx.send((i, step));
            }
            // One bounded settle for the whole job's measured-freed audit entry.
            let mut measured_total = 0i64;
            for (fs, before) in &first_avail {
                let before = *before;
                measured_total +=
                    settle_once_with(|| avail(fs), before, Duration::from_millis(1200)).max(0);
            }
            crate::cleanup::audit(serde_json::json!({
                "t": crate::util::now_secs(),
                "job": t,
                "applied": ok,
                "failed": failed,
                "freed_measured": measured_total,
                "seconds": started.elapsed().as_secs_f64(),
            }));
        });
        Job {
            title,
            steps: vec![Step::Pending; items.len()],
            items,
            rx,
            started: Instant::now(),
            finished: None,
        }
    }

    pub fn poll(&mut self) {
        while let Ok((i, s)) = self.rx.try_recv() {
            if let Some(slot) = self.steps.get_mut(i) {
                *slot = s;
            }
        }
        if self.finished.is_none()
            && self
                .steps
                .iter()
                .all(|s| matches!(s, Step::Done(_) | Step::Failed(_)))
        {
            self.finished = Some(Instant::now());
        }
    }

    pub fn done(&self) -> bool {
        self.finished.is_some()
    }

    fn counts(&self) -> (usize, usize, i64) {
        let mut c = (0, 0, 0i64);
        for s in &self.steps {
            match s {
                Step::Done(b) => {
                    c.0 += 1;
                    c.2 += (*b).max(0);
                }
                Step::Failed(_) => c.1 += 1,
                _ => {}
            }
        }
        c
    }
}

pub fn draw_job(f: &mut Frame, job: &Job, area: Rect) {
    let w = area.width.saturating_sub(8).min(120);
    let want = u16::try_from(job.items.len() + 9)
        .unwrap_or(u16::MAX)
        .max(10);
    let h = want
        .min(area.height.saturating_sub(2))
        .max(1)
        .min(area.height);
    let r = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    f.render_widget(Clear, r);
    let (ok, failed, freed) = job.counts();
    let total = job.items.len().max(1);
    let expected: u64 = job.items.iter().map(|i| i.frees).sum();
    let elapsed = job
        .finished
        .unwrap_or_else(Instant::now)
        .duration_since(job.started)
        .as_secs_f64();
    let title = if job.done() {
        format!(
            " {}: finished in {elapsed:.1}s · Enter or Esc to close ",
            job.title
        )
    } else {
        format!(" {}: running {elapsed:.0}s ", job.title)
    };
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(3),
    ])
    .split(inner);
    f.render_widget(
        Gauge::default()
            .gauge_style(Style::default().fg(if failed > 0 {
                Color::Yellow
            } else {
                Color::Green
            }))
            .ratio((ok + failed) as f64 / total as f64)
            .label(format!("{}/{} done", ok + failed, total)),
        parts[0],
    );
    f.render_widget(
        Paragraph::new(format!(
            "{ok} done · {failed} failed · freed {} measured on disk (expected about {})",
            human(freed),
            human(expected as i64)
        )),
        parts[1],
    );
    let rows: Vec<Row> = job
        .items
        .iter()
        .zip(&job.steps)
        .map(|(it, s)| {
            let (mark, note, c) = match s {
                Step::Pending => ("  ", String::new(), Color::DarkGray),
                Step::Running => ("..", "running".into(), Color::Cyan),
                Step::Done(b) => ("OK", format!("freed {}", human((*b).max(0))), Color::Green),
                Step::Failed(e) => ("!!", e.clone(), Color::Red),
            };
            Row::new(vec![
                mark.to_string(),
                human(it.frees as i64),
                it.what.clone(),
                note,
            ])
            .style(Style::default().fg(c))
        })
        .collect();
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Length(11),
                Constraint::Percentage(55),
                Constraint::Min(10),
            ],
        )
        .header(hdr(&["", "expected", "what", "result"])),
        parts[2],
    );
}

// --------------------------------------------------------------- docker ----

fn docker_rows(r: &Report, sub: usize) -> usize {
    match sub {
        D_OVERVIEW => 0,
        D_STACKS => r.stacks().len(),
        D_CONTAINERS => r.containers.len(),
        D_IMAGES => r.images.len(),
        D_VOLUMES => r.volumes.len(),
        D_LOGS => r.containers.iter().filter(|c| c.log_bytes > 0).count(),
        _ => r.on_disk.len(),
    }
}

pub(crate) fn image_pick_key(im: &crate::docker::Image) -> String {
    format!("{}\t{}\t{}", im.runtime, im.id, im.name)
}

/// Same in-use guard as single-image removal (`docker_action`), so UNUSED
/// rows and bulk candidates always match what per-image removal permits.
pub(crate) fn image_in_use(r: &Report, i: usize) -> bool {
    r.images
        .get(i)
        .is_none_or(|im| im.containers > 0 || !r.users_of_image(i).is_empty())
}

pub(crate) fn unused_image_indices(r: &Report) -> Vec<usize> {
    (0..r.images.len())
        .filter(|&i| !image_in_use(r, i))
        .collect()
}

pub(crate) fn image_items_for_indices(r: &Report, idxs: &[usize]) -> Vec<Item> {
    let mut items = Vec::new();
    for &i in idxs {
        if image_in_use(r, i) {
            continue;
        }
        if let Ok(Some((mut batch, _))) = docker_action(r, D_IMAGES, i, KeyCode::Char('x')) {
            items.append(&mut batch);
        }
    }
    items
}

pub(crate) fn image_picked_items(r: &Report, picks: &BTreeSet<String>) -> Vec<Item> {
    let idxs: Vec<usize> = r
        .images
        .iter()
        .enumerate()
        .filter(|(_, im)| picks.contains(&image_pick_key(im)))
        .map(|(i, _)| i)
        .collect();
    image_items_for_indices(r, &idxs)
}

fn draw_image_action_bar(f: &mut Frame, r: &Report, picks: &BTreeSet<String>, area: Rect) {
    let unused = unused_image_indices(r);
    let b_unused: u64 = unused
        .iter()
        .map(|&i| r.images[i].unique)
        .fold(0u64, u64::saturating_add);
    let mut p_count = 0usize;
    let mut b_picked = 0u64;
    for (i, im) in r.images.iter().enumerate() {
        if picks.contains(&image_pick_key(im)) && !image_in_use(r, i) {
            p_count += 1;
            b_picked = b_picked.saturating_add(im.unique);
        }
    }
    let kspan = |k: &str, color: Color| {
        Span::styled(
            format!(" {k} "),
            Style::default()
                .fg(Color::Black)
                .bg(color)
                .add_modifier(Modifier::BOLD),
        )
    };
    let line1 = Line::from(vec![
        Span::styled(
            "Unused images: ",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{} ({})", unused.len(), human(b_unused as i64)),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("    ·    "),
        Span::styled("Picked: ", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(
            format!("{p_count} ({})", human(b_picked as i64)),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "   ·   in-use images protected",
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    let line2 = Line::from(vec![
        kspan("u", Color::Yellow),
        Span::raw(" remove ALL unused  "),
        kspan("Space", Color::Yellow),
        Span::raw(" pick/unpick  "),
        kspan("a", Color::Cyan),
        Span::raw(" pick all unused  "),
        kspan("c", Color::DarkGray),
        Span::raw(" clear  "),
        kspan("A", Color::Green),
        Span::raw(" apply picked"),
    ]);
    f.render_widget(
        Paragraph::new(vec![line1, line2]).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(" Bulk image cleanup (asks confirmation before removing) "),
        ),
        area,
    );
}

fn log_containers(r: &Report) -> Vec<usize> {
    let mut v: Vec<usize> = (0..r.containers.len())
        .filter(|&i| r.containers[i].log_bytes > 0)
        .collect();
    v.sort_by_key(|&i| std::cmp::Reverse(r.containers[i].log_bytes));
    v
}

fn stack_of(c: &crate::docker::Container) -> String {
    c.project.clone().unwrap_or_else(|| "-".into())
}

fn truncate_log(c: &crate::docker::Container) -> Option<Item> {
    (!c.log_path.is_empty() && c.log_bytes > 10 << 20).then(|| Item {
        level: 2,
        what: format!(
            "truncate the log of container {} (keep its last 10 MiB aside)",
            c.name
        ),
        action: Action::TailAndTruncate {
            path: c.log_path.clone().into(),
            keep: 10 << 20,
        },
        frees: c.log_bytes.saturating_sub(10 << 20),
        provenance: crate::cleanup::Provenance::Unprovenanced,
    })
}

fn docker_run(what: String, args: &[&str], frees: u64) -> Item {
    runtime_run("docker", what, args, frees)
}

/// An action run with the container runtime that owns the resource.
fn runtime_run(runtime: &str, what: String, args: &[&str], frees: u64) -> Item {
    Item {
        level: 3,
        what,
        action: Action::Run {
            program: crate::docker::program(runtime).into(),
            args: args.iter().map(|s| s.to_string()).collect(),
        },
        frees,
        provenance: crate::cleanup::Provenance::Unprovenanced,
    }
}

fn draw_docker_overview(f: &mut Frame, r: &Report, area: Rect) {
    let running = r.containers.iter().filter(|c| c.running()).count();
    let unused_img: u64 = r.unused_images().map(|i| i.unique).sum();
    let unused_vol: u64 = r.unused_volumes().map(|v| v.size).sum();
    let stopped_w: u64 = r
        .containers
        .iter()
        .filter(|c| !c.running())
        .map(|c| c.writable)
        .sum();
    let total =
        r.images_total() + r.writable_total() + r.logs_total() + r.volumes_total() + r.build_cache;
    let row = |k: &str, b: u64, note: String| {
        Row::new(vec![
            k.to_string(),
            human(b as i64),
            format!("{:>5.1}%", b as f64 * 100.0 / total.max(1) as f64),
            note,
        ])
    };
    let rows = vec![
        row(
            "Images",
            r.images_total(),
            format!(
                "{} images · {} unused, {} reclaimable",
                r.images.len(),
                r.unused_images().count(),
                human(unused_img as i64)
            ),
        ),
        row(
            "Containers (writable layers)",
            r.writable_total(),
            format!(
                "{} running, {} stopped · stopped hold {}",
                running,
                r.containers.len() - running,
                human(stopped_w as i64)
            ),
        ),
        row(
            "Container logs",
            r.logs_total(),
            format!(
                "{} containers log; biggest {}",
                log_containers(r).len(),
                log_containers(r)
                    .first()
                    .map(|&i| r.containers[i].name.clone())
                    .unwrap_or_default()
            ),
        ),
        row(
            "Volumes",
            r.volumes_total(),
            format!(
                "{} volumes · {} unused ({})",
                r.volumes.len(),
                r.unused_volumes().count(),
                human(unused_vol as i64)
            ),
        ),
        row(
            "Build cache",
            r.build_cache,
            format!("{} reclaimable", human(r.build_cache_reclaimable as i64)),
        ),
    ];
    let parts = Layout::vertical([Constraint::Length(9), Constraint::Min(4)]).split(area);
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(30),
                Constraint::Length(11),
                Constraint::Length(7),
                Constraint::Min(20),
            ],
        )
        .header(hdr(&["what", "size", "share", "details"]))
        .block(Block::default().borders(Borders::ALL).title(format!(
            " Docker uses {} · data root {} ",
            human(total as i64),
            r.root_dir
        ))),
        parts[0],
    );
    let stacks = r.stacks();
    let srows: Vec<Row> = stacks
        .iter()
        .take(12)
        .map(|s| {
            Row::new(vec![
                s.name.clone(),
                format!("{}/{}", s.running, s.containers.len()),
                human(s.total() as i64),
                s.working_dir.clone().unwrap_or_default(),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            srows,
            [
                Constraint::Length(30),
                Constraint::Length(8),
                Constraint::Length(11),
                Constraint::Min(20),
            ],
        )
        .header(hdr(&["stack", "running", "uses", "source folder"]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Biggest stacks (→ Stacks for details) "),
        ),
        parts[1],
    );
}

fn draw_docker_list(
    f: &mut Frame,
    r: &Report,
    sub: usize,
    area: Rect,
    state: &mut TableState,
    img_picks: &BTreeSet<String>,
) {
    let block = |t: String| Block::default().borders(Borders::ALL).title(t);
    match sub {
        D_STACKS => {
            let st = r.stacks();
            let rows: Vec<Row> = st
                .iter()
                .map(|s| {
                    Row::new(vec![
                        s.name.clone(),
                        format!("{}/{}", s.running, s.containers.len()),
                        human(s.total() as i64),
                        human(s.image_bytes as i64),
                        human(s.writable as i64),
                        human(s.logs as i64),
                        human(s.volume_bytes as i64),
                        s.working_dir.clone().unwrap_or_else(|| "-".into()),
                    ])
                })
                .collect();
            f.render_stateful_widget(
                Table::new(
                    rows,
                    [
                        Constraint::Length(26),
                        Constraint::Length(8),
                        Constraint::Length(11),
                        Constraint::Length(11),
                        Constraint::Length(11),
                        Constraint::Length(11),
                        Constraint::Length(11),
                        Constraint::Min(16),
                    ],
                )
                .header(hdr(&[
                    "stack", "running", "total", "images", "writable", "logs", "volumes", "source",
                ]))
                .block(block(format!(
                    " {} compose stacks · Enter: stack page · t: truncate its big logs ",
                    st.len()
                )))
                .row_highlight_style(hl()),
                area,
                state,
            );
        }
        D_CONTAINERS => {
            let rows: Vec<Row> = r
                .containers
                .iter()
                .map(|c| {
                    let st = if c.running() {
                        Color::Green
                    } else {
                        Color::Yellow
                    };
                    Row::new(vec![
                        if c.runtime == "podman" {
                            format!("{} [podman]", c.name)
                        } else {
                            c.name.clone()
                        },
                        c.state.clone(),
                        stack_of(c),
                        human((c.writable + c.log_bytes) as i64),
                        human(c.writable as i64),
                        human(c.log_bytes as i64),
                        c.mounts.len().to_string(),
                        c.image.clone(),
                    ])
                    .style(Style::default().fg(st))
                })
                .collect();
            f.render_stateful_widget(
                Table::new(
                    rows,
                    [
                        Constraint::Length(26),
                        Constraint::Length(9),
                        Constraint::Length(16),
                        Constraint::Length(11),
                        Constraint::Length(11),
                        Constraint::Length(11),
                        Constraint::Length(7),
                        Constraint::Min(16),
                    ],
                )
                .header(hdr(&[
                    "container",
                    "state",
                    "stack",
                    "uses",
                    "writable",
                    "log",
                    "mounts",
                    "image",
                ]))
                .block(block(format!(
                    " {} containers · Enter: details · t: truncate log · x: remove (stopped only) ",
                    r.containers.len()
                )))
                .row_highlight_style(hl()),
                area,
                state,
            );
        }
        D_IMAGES => {
            let image_users = r.image_users();
            let unused_of = |i: usize| !image_in_use(r, i);
            let n_unused = unused_image_indices(r).len();
            let b_unused: u64 = (0..r.images.len())
                .filter(|&i| unused_of(i))
                .map(|i| r.images[i].unique)
                .sum();
            let rows: Vec<Row> = r
                .images
                .iter()
                .enumerate()
                .map(|(i, im)| {
                    let unused = unused_of(i);
                    let users: Vec<String> = image_users[i]
                        .iter()
                        .map(|&c| r.containers[c].name.clone())
                        .collect();
                    let status = if unused {
                        "UNUSED".to_string()
                    } else {
                        format!("{} container(s)", users.len().max(im.containers as usize))
                    };
                    let group = if unused { "UNUSED" } else { "IN USE" };
                    let picked = unused && img_picks.contains(&image_pick_key(im));
                    let mark = if !unused {
                        " - "
                    } else if picked {
                        "[x]"
                    } else {
                        "[ ]"
                    };
                    let st = if picked {
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD)
                    } else if unused {
                        Style::default().fg(Color::Yellow)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    Row::new(vec![
                        mark.to_string(),
                        group.to_string(),
                        im.name.clone(),
                        human(im.size as i64),
                        human(im.unique as i64),
                        human(im.shared as i64),
                        status,
                        im.created.clone(),
                        users.join(", "),
                    ])
                    .style(st)
                })
                .collect();
            f.render_stateful_widget(
                Table::new(
                    rows,
                    [
                        Constraint::Length(4),
                        Constraint::Length(8),
                        Constraint::Min(24),
                        Constraint::Length(10),
                        Constraint::Length(10),
                        Constraint::Length(10),
                        Constraint::Length(14),
                        Constraint::Length(12),
                        Constraint::Min(12),
                    ],
                )
                .header(hdr(&[
                    "pick", "group", "image", "size", "unique", "shared", "status", "created",
                    "used by",
                ]))
                .block(block(format!(
                    " {} images ({} unused, {}) · x remove one · Space pick multiple ",
                    r.images.len(),
                    n_unused,
                    human(b_unused as i64)
                )))
                .row_highlight_style(hl()),
                area,
                state,
            );
        }
        D_VOLUMES => {
            let unused_of = |i: usize| r.volumes[i].links == 0 && r.users_of_volume(i).is_empty();
            let n_unused = (0..r.volumes.len()).filter(|&i| unused_of(i)).count();
            let b_unused: u64 = (0..r.volumes.len())
                .filter(|&i| unused_of(i))
                .map(|i| r.volumes[i].size)
                .sum();
            let rows: Vec<Row> = r
                .volumes
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let users: Vec<String> = r
                        .users_of_volume(i)
                        .iter()
                        .map(|&c| r.containers[c].name.clone())
                        .collect();
                    let unused = v.links == 0 && users.is_empty();
                    let first_of_group = i == 0 || unused_of(i) != unused_of(i - 1);
                    let group = match (first_of_group, unused) {
                        (true, false) => format!("IN USE ({})", r.volumes.len() - n_unused),
                        (true, true) => format!("UNUSED ({n_unused}, {})", human(b_unused as i64)),
                        _ => String::new(),
                    };
                    Row::new(vec![
                        group,
                        v.compose_name
                            .clone()
                            .unwrap_or_else(|| v.name.chars().take(28).collect()),
                        human(v.size as i64),
                        v.project.clone().unwrap_or_else(|| "-".into()),
                        if unused {
                            "UNUSED".into()
                        } else {
                            users.join(", ")
                        },
                        v.mountpoint.clone(),
                    ])
                    .style(Style::default().fg(if unused {
                        Color::Yellow
                    } else {
                        Color::Reset
                    }))
                })
                .collect();
            f.render_stateful_widget(
                Table::new(
                    rows,
                    [
                        Constraint::Length(20),
                        Constraint::Length(30),
                        Constraint::Length(11),
                        Constraint::Length(16),
                        Constraint::Length(30),
                        Constraint::Min(16),
                    ],
                )
                .header(hdr(&[
                    "group", "volume", "size", "stack", "used by", "on disk",
                ]))
                .block(block(format!(
                    " {} volumes, {} · Enter: details · x: remove unused (RISKY) ",
                    r.volumes.len(),
                    human(r.volumes_total() as i64)
                )))
                .row_highlight_style(hl()),
                area,
                state,
            );
        }
        D_LOGS => {
            let rows: Vec<Row> = log_containers(r)
                .iter()
                .map(|&i| {
                    let c = &r.containers[i];
                    Row::new(vec![
                        human(c.log_bytes as i64),
                        c.name.clone(),
                        stack_of(c),
                        c.state.clone(),
                        c.log_path.clone(),
                    ])
                })
                .collect();
            f.render_stateful_widget(
                Table::new(
                    rows,
                    [
                        Constraint::Length(11),
                        Constraint::Length(26),
                        Constraint::Length(16),
                        Constraint::Length(9),
                        Constraint::Min(20),
                    ],
                )
                .header(hdr(&["size", "container", "stack", "state", "log file"]))
                .block(block(format!(
                    " Container logs: {} · t: truncate (keeps the last 10 MiB aside) ",
                    human(r.logs_total() as i64)
                )))
                .row_highlight_style(hl()),
                area,
                state,
            );
        }
        _ => {
            let explain = |p: &str| -> &str {
                if p.ends_with("/overlay2") {
                    "image layers and container writable layers"
                } else if p.ends_with("/volumes") {
                    "named and anonymous volumes"
                } else if p.ends_with("/containers") {
                    "container config and json logs"
                } else if p.ends_with("/buildkit") {
                    "build cache"
                } else if p.contains("containerd") && p.contains("snapshot") {
                    "containerd snapshots (image layers)"
                } else if p.contains("containerd") && p.contains("content") {
                    "containerd content store (downloaded layers)"
                } else if p.ends_with("/image") {
                    "image metadata"
                } else {
                    ""
                }
            };
            let rows: Vec<Row> = r
                .on_disk
                .iter()
                .map(|(p, b)| Row::new(vec![human(*b as i64), p.clone(), explain(p).to_string()]))
                .collect();
            f.render_stateful_widget(
                Table::new(rows, [Constraint::Length(11), Constraint::Percentage(50), Constraint::Min(20)])
                    .header(hdr(&["size", "folder", "what it holds"]))
                    .block(block(format!(" Docker and containerd storage on disk · build cache {} ({} reclaimable) · b: prune build cache ", human(r.build_cache as i64), human(r.build_cache_reclaimable as i64))))
                    .row_highlight_style(hl()),
                area,
                state,
            );
        }
    }
}

fn kv(k: &str, v: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{k:<12}"), Style::default().fg(Color::Cyan)),
        Span::raw(v),
    ])
}

fn draw_stack_page(f: &mut Frame, r: &Report, s: &Stack, area: Rect) {
    let parts = Layout::vertical([
        Constraint::Length(8),
        Constraint::Min(5),
        Constraint::Length(8),
    ])
    .split(area);
    let info = vec![
        kv("stack", s.name.clone()),
        kv(
            "source",
            s.working_dir
                .clone()
                .unwrap_or_else(|| "- (not started by compose)".into()),
        ),
        kv(
            "compose",
            if s.config_files.is_empty() {
                "-".into()
            } else {
                s.config_files.join("  ")
            },
        ),
        kv(
            "containers",
            format!("{} ({} running)", s.containers.len(), s.running),
        ),
        kv(
            "uses",
            format!(
                "{} total: images {} · writable {} · logs {} · volumes {}",
                human(s.total() as i64),
                human(s.image_bytes as i64),
                human(s.writable as i64),
                human(s.logs as i64),
                human(s.volume_bytes as i64)
            ),
        ),
        Line::from("keys  t truncate this stack's big logs · Esc back")
            .style(Style::default().fg(Color::DarkGray)),
    ];
    f.render_widget(
        Paragraph::new(info).block(Block::default().borders(Borders::ALL).title(" Stack ")),
        parts[0],
    );
    let crow: Vec<Row> = s
        .containers
        .iter()
        .map(|&i| {
            let c = &r.containers[i];
            Row::new(vec![
                c.service.clone().unwrap_or_else(|| c.name.clone()),
                c.name.clone(),
                c.status.clone(),
                human(c.writable as i64),
                human(c.log_bytes as i64),
                c.image.clone(),
                c.ports.clone(),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            crow,
            [
                Constraint::Length(16),
                Constraint::Length(24),
                Constraint::Length(22),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(30),
                Constraint::Min(10),
            ],
        )
        .header(hdr(&[
            "service",
            "container",
            "status",
            "writable",
            "log",
            "image",
            "ports",
        ]))
        .block(Block::default().borders(Borders::ALL).title(" Services ")),
        parts[1],
    );
    let bottom = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(parts[2]);
    let irows: Vec<Row> = s
        .images
        .iter()
        .map(|&i| {
            Row::new(vec![
                human(r.images[i].unique as i64),
                r.images[i].name.clone(),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(irows, [Constraint::Length(10), Constraint::Min(10)])
            .header(hdr(&["unique", "image"]))
            .block(Block::default().borders(Borders::ALL).title(" Images ")),
        bottom[0],
    );
    let vrows: Vec<Row> = s
        .volumes
        .iter()
        .map(|&v| {
            Row::new(vec![
                human(r.volumes[v].size as i64),
                r.volumes[v]
                    .compose_name
                    .clone()
                    .unwrap_or_else(|| r.volumes[v].name.clone()),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(vrows, [Constraint::Length(10), Constraint::Min(10)])
            .header(hdr(&["size", "volume"]))
            .block(Block::default().borders(Borders::ALL).title(" Volumes ")),
        bottom[1],
    );
}

fn draw_docker_detail(f: &mut Frame, app: &App, r: &Report, sub: usize, i: usize, area: Rect) {
    let mut lines: Vec<Line> = Vec::new();
    let title;
    match sub {
        D_STACKS => {
            if let Some(s) = r.stacks().get(i) {
                draw_stack_page(f, r, s, area);
            }
            return;
        }
        D_CONTAINERS | D_LOGS => {
            let ci = if sub == D_LOGS {
                log_containers(r).get(i).copied()
            } else {
                Some(i)
            };
            let Some(c) = ci.and_then(|ci| r.containers.get(ci)) else {
                return;
            };
            title = format!(" Container {} ", c.name);
            lines.push(kv(
                "name",
                format!("{} ({})", c.name, crate::docker::program(c.runtime)),
            ));
            lines.push(kv("id", c.id.clone()));
            lines.push(kv(
                "state",
                format!(
                    "{} · {} {}",
                    c.state,
                    c.status,
                    if c.health.is_empty() {
                        String::new()
                    } else {
                        format!("· health {}", c.health)
                    }
                ),
            ));
            lines.push(kv(
                "stack",
                format!(
                    "{} · service {}",
                    stack_of(c),
                    c.service.clone().unwrap_or_else(|| "-".into())
                ),
            ));
            lines.push(kv(
                "source",
                c.working_dir.clone().unwrap_or_else(|| "-".into()),
            ));
            lines.push(kv("image", c.image.clone()));
            lines.push(kv("command", c.command.clone()));
            lines.push(kv("created", format!("{} ({})", c.created, c.running_for)));
            lines.push(kv(
                "ports",
                if c.ports.is_empty() {
                    "-".into()
                } else {
                    c.ports.clone()
                },
            ));
            lines.push(kv("networks", c.networks.join(", ")));
            lines.push(kv(
                "disk",
                format!(
                    "writable layer {} · log {} · total {}",
                    human(c.writable as i64),
                    human(c.log_bytes as i64),
                    human((c.writable + c.log_bytes) as i64)
                ),
            ));
            lines.push(kv(
                "log file",
                if c.log_path.is_empty() {
                    "-".into()
                } else {
                    c.log_path.clone()
                },
            ));
            lines.push(Line::from(""));
            lines.push(Line::from("mounts").style(Style::default().add_modifier(Modifier::BOLD)));
            for m in &c.mounts {
                let vol = r.volume_for_mount(m).map(|v| &r.volumes[v]);
                lines.push(Line::from(match vol {
                    Some(v) => format!(
                        "  volume {}  {}  {}",
                        v.compose_name.clone().unwrap_or_else(|| v.name.clone()),
                        human(v.size as i64),
                        v.mountpoint
                    ),
                    None => format!("  {m}"),
                }));
            }
            let res = app.v.inside.get(&c.name);
            inside_lines(
                "inside its writable layer (what it writes into itself)",
                res,
                &mut lines,
            );
            if let Some(Ok(v)) = res {
                if let Some(advice) = crate::docker::layer_advice(c, v) {
                    lines.push(
                        Line::from(format!("advice {advice}"))
                            .style(Style::default().fg(Color::Yellow)),
                    );
                }
            }
            lines.push(Line::from(""));
            let rt = crate::docker::program(c.runtime);
            lines.push(
                Line::from(format!(
                    "next   {rt} logs --tail 50 {} · {rt} inspect {}",
                    c.name, c.name
                ))
                .style(Style::default().fg(Color::Cyan)),
            );
            lines.push(
                Line::from("keys   t truncate log · x remove (stopped only) · Esc back")
                    .style(Style::default().fg(Color::DarkGray)),
            );
        }
        D_IMAGES => {
            let Some(im) = r.images.get(i) else { return };
            title = format!(" Image {} ", im.name);
            lines.push(kv("image", im.name.clone()));
            lines.push(kv("id", im.id.clone()));
            lines.push(kv(
                "size",
                format!(
                    "{} · unique {} · shared with other images {}",
                    human(im.size as i64),
                    human(im.unique as i64),
                    human(im.shared as i64)
                ),
            ));
            lines.push(kv("created", im.created.clone()));
            lines.push(Line::from(""));
            let users = r.users_of_image(i);
            lines.push(
                Line::from(format!("used by {} container(s)", users.len()))
                    .style(Style::default().add_modifier(Modifier::BOLD)),
            );
            for c in users {
                let c = &r.containers[c];
                lines.push(Line::from(format!(
                    "  {}  {}  stack {}",
                    c.name,
                    c.state,
                    stack_of(c)
                )));
            }
            lines.push(Line::from(""));
            lines.push(
                Line::from(
                    "removing an unused image frees its unique size; docker pull brings it back",
                )
                .style(Style::default().fg(Color::DarkGray)),
            );
            lines.push(
                Line::from("keys   x remove (unused only) · Esc back")
                    .style(Style::default().fg(Color::DarkGray)),
            );
        }
        D_VOLUMES => {
            let Some(v) = r.volumes.get(i) else { return };
            title = format!(
                " Volume {} ",
                v.compose_name.clone().unwrap_or_else(|| v.name.clone())
            );
            lines.push(kv("name", v.name.clone()));
            lines.push(kv(
                "stack",
                format!(
                    "{} · compose volume {}",
                    v.project.clone().unwrap_or_else(|| "-".into()),
                    v.compose_name.clone().unwrap_or_else(|| "-".into())
                ),
            ));
            lines.push(kv("size", human(v.size as i64)));
            lines.push(kv("driver", v.driver.clone()));
            lines.push(kv("on disk", v.mountpoint.clone()));
            lines.push(Line::from(""));
            let users = r.users_of_volume(i);
            lines.push(
                Line::from(format!(
                    "mounted by {} container(s) (docker counts {} links)",
                    users.len(),
                    v.links
                ))
                .style(Style::default().add_modifier(Modifier::BOLD)),
            );
            for c in users {
                let c = &r.containers[c];
                lines.push(Line::from(format!("  {}  {}", c.name, c.state)));
            }
            inside_lines("inside the volume", app.v.inside.get(&v.name), &mut lines);
            lines.push(Line::from(""));
            lines.push(
                Line::from(
                    "RISKY: a volume can hold a database or uploads; removing it cannot be undone",
                )
                .style(Style::default().fg(Color::Red)),
            );
            lines.push(
                Line::from("keys   x remove (unused only, confirm with D) · Esc back")
                    .style(Style::default().fg(Color::DarkGray)),
            );
        }
        _ => return,
    }
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title(title)),
        area,
    );
}

pub(super) fn draw_docker(f: &mut Frame, app: &App, area: Rect, state: &mut TableState) {
    let Some(r) = &app.data.docker else {
        f.render_widget(
            Paragraph::new("Docker is not available on this host.")
                .block(Block::default().borders(Borders::ALL)),
            area,
        );
        return;
    };
    let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(4)]).split(area);
    f.render_widget(
        Tabs::new(DSUB.to_vec())
            .select(app.v.dsub)
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Yellow))
            .divider("│"),
        parts[0],
    );
    if let Some((sub, key)) = &app.v.ddetail {
        match docker_index(r, *sub, key) {
            Some(i) => draw_docker_detail(f, app, r, *sub, i, parts[1]),
            None => f.render_widget(
                Paragraph::new(format!(
                    "{key} is no longer there (it changed in the last scan). Esc to go back."
                ))
                .block(Block::default().borders(Borders::ALL)),
                parts[1],
            ),
        }
        return;
    }
    if app.v.dsub == D_OVERVIEW {
        draw_docker_overview(f, r, parts[1]);
    } else if app.v.dsub == D_IMAGES {
        let sub_parts =
            Layout::vertical([Constraint::Length(4), Constraint::Min(4)]).split(parts[1]);
        draw_image_action_bar(f, r, &app.v.img_picks, sub_parts[0]);
        draw_docker_list(f, r, app.v.dsub, sub_parts[1], state, &app.v.img_picks);
    } else {
        draw_docker_list(f, r, app.v.dsub, parts[1], state, &app.v.img_picks);
    }
}

/// Walk a container's writable layer or a volume for the detail page.
fn load_inside(app: &mut App, r: &Report, sub: usize, key: &str) {
    let res = match sub {
        D_CONTAINERS | D_LOGS => r
            .containers
            .iter()
            .find(|c| c.name == key)
            .ok_or_else(|| "gone".to_string())
            .and_then(|c| crate::docker::upper_dir(c.runtime, &c.id).map_err(|e| format!("{e:#}")))
            .and_then(|d| crate::docker::inside(&d, 8).map_err(|e| format!("{e:#}"))),
        D_VOLUMES => r
            .volumes
            .iter()
            .find(|v| v.name == key)
            .ok_or_else(|| "gone".to_string())
            .and_then(|v| crate::docker::inside(&v.mountpoint, 8).map_err(|e| format!("{e:#}"))),
        _ => return,
    };
    app.v.inside.insert(key.to_string(), res);
}

fn inside_lines(
    title: &str,
    res: Option<&Result<Vec<(String, u64)>, String>>,
    lines: &mut Vec<Line<'static>>,
) {
    lines.push(Line::from(""));
    lines.push(Line::from(title.to_string()).style(Style::default().add_modifier(Modifier::BOLD)));
    match res {
        Some(Ok(v)) if v.is_empty() => lines.push(Line::from("  (empty)")),
        Some(Ok(v)) => {
            for (p, b) in v {
                let indent = if p.matches('/').count() > 1 {
                    "      "
                } else {
                    "  "
                };
                lines.push(Line::from(format!("{indent}{:>10}  {p}", human(*b as i64))));
            }
        }
        Some(Err(e)) => lines.push(
            Line::from(format!("  not available: {e}")).style(Style::default().fg(Color::DarkGray)),
        ),
        None => lines.push(
            Line::from("  (open the page again to load)")
                .style(Style::default().fg(Color::DarkGray)),
        ),
    }
}

/// The stable name of row `i` in a Docker sub-view.
fn docker_key(r: &Report, sub: usize, i: usize) -> Option<String> {
    match sub {
        D_STACKS => r.stacks().get(i).map(|s| s.name.clone()),
        D_CONTAINERS => r.containers.get(i).map(|c| c.name.clone()),
        D_LOGS => log_containers(r)
            .get(i)
            .map(|&c| r.containers[c].name.clone()),
        D_IMAGES => r.images.get(i).map(|x| x.name.clone()),
        D_VOLUMES => r.volumes.get(i).map(|x| x.name.clone()),
        _ => None,
    }
}

/// The current row of the resource named `key` in a Docker sub-view.
fn docker_index(r: &Report, sub: usize, key: &str) -> Option<usize> {
    match sub {
        D_STACKS => r.stacks().iter().position(|s| s.name == key),
        D_CONTAINERS => r.containers.iter().position(|c| c.name == key),
        D_LOGS => log_containers(r)
            .iter()
            .position(|&c| r.containers[c].name == key),
        D_IMAGES => r.images.iter().position(|x| x.name == key),
        D_VOLUMES => r.volumes.iter().position(|x| x.name == key),
        _ => None,
    }
}

/// The action for a key on the Docker views, if any.
pub(crate) fn docker_action(
    r: &Report,
    sub: usize,
    i: usize,
    code: KeyCode,
) -> Result<Option<(Vec<Item>, bool)>, String> {
    let c_at = |i: usize| -> Option<&crate::docker::Container> {
        if sub == D_LOGS {
            log_containers(r).get(i).map(|&c| &r.containers[c])
        } else {
            r.containers.get(i)
        }
    };
    match (sub, code) {
        (D_CONTAINERS | D_LOGS, KeyCode::Char('t')) => {
            let c = c_at(i).ok_or("no container")?;
            Ok(Some((
                vec![truncate_log(c).ok_or(format!("the log of {} is under 10 MiB", c.name))?],
                false,
            )))
        }
        (D_STACKS, KeyCode::Char('t')) => {
            let st = r.stacks();
            let s = st.get(i).ok_or("no stack")?;
            let items: Vec<Item> = s
                .containers
                .iter()
                .filter_map(|&c| truncate_log(&r.containers[c]))
                .collect();
            if items.is_empty() {
                return Err(format!("no log over 10 MiB in stack {}", s.name));
            }
            Ok(Some((items, false)))
        }
        (D_CONTAINERS, KeyCode::Char('x')) => {
            let c = c_at(i).ok_or("no container")?;
            if c.running() {
                return Err(format!(
                    "{} is running; stop it first (docker stop {})",
                    c.name, c.name
                ));
            }
            // Its writable layer may hold the only copy of data: RISKY.
            Ok(Some((
                vec![runtime_run(
                    c.runtime,
                    format!(
                        "remove stopped {} container {} and files written inside it",
                        crate::docker::program(c.runtime),
                        c.name
                    ),
                    &["rm", &c.id],
                    c.writable + c.log_bytes,
                )],
                true,
            )))
        }
        (D_IMAGES, KeyCode::Char('x')) => {
            let im = r.images.get(i).ok_or("no image")?;
            if im.containers > 0 || !r.users_of_image(i).is_empty() {
                return Err(format!("{} is used by a container", im.name));
            }
            // A tag is removed by name (removing by ID fails when the image
            // has several tags, and would remove all of them); only an
            // untagged image is removed by its ID.
            let id = if im.name.starts_with("<none>") && !im.id.is_empty() {
                im.id.clone()
            } else {
                im.name.clone()
            };
            Ok(Some((
                vec![runtime_run(
                    im.runtime,
                    format!(
                        "remove unused {} image {}",
                        crate::docker::program(im.runtime),
                        im.name
                    ),
                    &["image", "rm", &id],
                    im.unique,
                )],
                false,
            )))
        }
        (D_VOLUMES, KeyCode::Char('x')) => {
            let v = r.volumes.get(i).ok_or("no volume")?;
            if v.links > 0 || !r.users_of_volume(i).is_empty() {
                return Err(format!("volume {} is used by a container", v.name));
            }
            Ok(Some((
                vec![runtime_run(
                    v.runtime,
                    format!(
                        "delete unused {} volume {} (data is lost)",
                        crate::docker::program(v.runtime),
                        v.name
                    ),
                    &["volume", "rm", &v.name],
                    v.size,
                )],
                true,
            )))
        }
        (D_STORAGE, KeyCode::Char('b')) => {
            if r.build_cache_reclaimable == 0 {
                return Err("no reclaimable build cache".into());
            }
            Ok(Some((
                vec![docker_run(
                    "prune Docker build cache unused for 7 days".into(),
                    &["builder", "prune", "-f", "--filter", "until=168h"],
                    r.build_cache_reclaimable,
                )],
                false,
            )))
        }
        _ => Ok(None),
    }
}

// ----------------------------------------------------------------- logs ----

/// What a log belongs to: (category, owner).
pub fn log_owner(l: &LogFile, projects: &[Project]) -> (&'static str, String) {
    let p = l.path.as_str();
    if l.kind == LogKind::Docker {
        return (
            "Docker container",
            l.container.clone().unwrap_or_else(|| "container".into()),
        );
    }
    if p.contains("/journal/") {
        return ("Journal", "systemd-journald".into());
    }
    if let Some((_, rest)) = p.split_once("/.pm2/logs/") {
        let base = rest.trim_end_matches(".log");
        let base = base.split("__").next().unwrap_or(base);
        let app = ["-out", "-error", "-err"]
            .iter()
            .find_map(|s| base.strip_suffix(s))
            .unwrap_or(base);
        return ("pm2", app.to_string());
    }
    let dotnet = l
        .writer
        .as_deref()
        .is_some_and(|w| w.split(' ').nth(1) == Some("dotnet"));
    let app = if dotnet { ".NET" } else { "App" };
    if let Some(proj) = projects
        .iter()
        .find(|x| p.starts_with(&format!("{}/", x.path)))
    {
        let dn = dotnet || proj.kinds.contains(&".net");
        return (if dn { ".NET" } else { "App" }, proj.name.clone());
    }
    let unit = l
        .service
        .as_deref()
        .map(|s| s.trim_end_matches(".service").to_string());
    if let Some(rest) = p.strip_prefix("/var/log/") {
        let first = rest.split('/').next().unwrap_or(rest);
        let base = first.split(['.', '-']).next().unwrap_or(first);
        const WEB: &[&str] = &[
            "nginx", "apache2", "httpd", "caddy", "traefik", "haproxy", "lighttpd", "varnish",
        ];
        const DB: &[&str] = &[
            "mysql",
            "mariadb",
            "postgresql",
            "mongodb",
            "redis",
            "clickhouse-server",
            "clickhouse",
            "elasticsearch",
            "opensearch",
            "rabbitmq",
            "kafka",
        ];
        const OS: &[&str] = &[
            "syslog",
            "messages",
            "kern",
            "auth",
            "secure",
            "dpkg",
            "apt",
            "installer",
            "cloud-init",
            "cloud-init-output",
            "unattended-upgrades",
            "audit",
            "sysstat",
            "btmp",
            "wtmp",
            "lastlog",
            "faillog",
            "boot",
            "dmesg",
            "alternatives",
            "ufw",
            "fail2ban",
            "private",
            "landscape",
            "apport",
            "sssd",
            "cron",
            "maillog",
            "mail",
            "user",
            "daemon",
            "debug",
            "ubuntu-advantage",
            "dist-upgrade",
            "fontconfig",
            "bootstrap",
            "yum",
            "dnf",
            "anaconda",
            "tuned",
            "chrony",
            "README",
        ];
        if WEB.contains(&base) || WEB.contains(&first) {
            return ("Web server", first.to_string());
        }
        if DB.contains(&base) || DB.contains(&first) {
            return ("Database", first.to_string());
        }
        if OS.contains(&base) {
            return ("Operating system", base.to_string());
        }
        // App logs are grouped under the systemd service writing them.
        return (
            app,
            unit.unwrap_or_else(|| {
                if rest.contains('/') {
                    first.to_string()
                } else {
                    base.to_string()
                }
            }),
        );
    }
    if let Some(u) = unit {
        return (app, u);
    }
    let parts: Vec<&str> = p.trim_start_matches('/').split('/').collect();
    let owner = match parts.as_slice() {
        ["opt" | "srv", name, ..] => name.to_string(),
        ["home", user, ..] => format!("home of {user}"),
        ["root", ..] => "home of root".into(),
        ["var", "lib", name, ..] => name.to_string(),
        _ => parts
            .get(parts.len().saturating_sub(2))
            .unwrap_or(&"other")
            .to_string(),
    };
    (app, owner)
}

struct LogGroup {
    key: String,
    category: &'static str,
    owner: String,
    files: Vec<usize>,
    total: u64,
    rotated: u64,
    newest: i64,
}

fn log_groups(app: &App) -> Vec<LogGroup> {
    let mut m: BTreeMap<String, LogGroup> = BTreeMap::new();
    for (i, l) in app.data.logs.iter().enumerate() {
        let (cat, owner) = log_owner(l, &app.data.projects);
        let key = format!("{cat}\u{1f}{owner}");
        let g = m.entry(key.clone()).or_insert_with(|| LogGroup {
            key,
            category: cat,
            owner,
            files: Vec::new(),
            total: 0,
            rotated: 0,
            newest: 0,
        });
        g.files.push(i);
        g.total += l.bytes;
        if l.rotated {
            g.rotated += l.bytes;
        }
        g.newest = g.newest.max(l.mtime);
    }
    let mut v: Vec<LogGroup> = m.into_values().collect();
    v.sort_by_key(|g| std::cmp::Reverse(g.total));
    v
}

enum LogRow {
    Group(usize),
    File(usize, usize),
}

fn log_rows(app: &App, groups: &[LogGroup]) -> Vec<LogRow> {
    let mut out = Vec::new();
    for (gi, g) in groups.iter().enumerate() {
        out.push(LogRow::Group(gi));
        if app.v.log_open.contains(&g.key) {
            out.extend(g.files.iter().map(|&f| LogRow::File(gi, f)));
        }
    }
    out
}

/// The last few lines of a text log, bounded and made printable.
pub(crate) fn tail_lines(path: &str, n: usize) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    if crate::cleanup::is_binary_log(std::path::Path::new(path))
        || path.ends_with(".gz")
        || path.ends_with(".xz")
        || path.ends_with(".zst")
    {
        return vec!["(compressed or binary; not shown)".into()];
    }
    // Never through a symlink: the file may have been swapped since the scan.
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(mut f) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|f| {
            if f.metadata()?.is_file() {
                Ok(f)
            } else {
                Err(std::io::Error::other("not a file"))
            }
        })
    else {
        return vec!["(cannot open)".into()];
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(4096)));
    let mut b = Vec::new();
    let _ = f.take(4096).read_to_end(&mut b);
    let text = String::from_utf8_lossy(&b);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| crate::insight::clean_text(l, 220))
        .collect()
}

pub(super) fn draw_logs(f: &mut Frame, app: &App, area: Rect, state: &mut TableState) {
    let now = crate::util::now_secs();
    let groups = log_groups(app);
    let rows = log_rows(app, &groups);
    let parts = Layout::vertical([Constraint::Min(6), Constraint::Length(12)]).split(area);
    let table_rows: Vec<Row> = rows
        .iter()
        .map(|r| match r {
            LogRow::Group(gi) => {
                let g = &groups[*gi];
                let open = app.v.log_open.contains(&g.key);
                Row::new(vec![
                    format!("{} {}", if open { "▾" } else { "▸" }, g.owner),
                    g.category.to_string(),
                    human(g.total as i64),
                    if g.files.len() == 1 {
                        "1 file".to_string()
                    } else {
                        format!("{} files", g.files.len())
                    },
                    if g.rotated > 0 {
                        format!("{} rotated", human(g.rotated as i64))
                    } else {
                        String::new()
                    },
                    crate::insight::age_text(g.newest, now),
                ])
                .style(Style::default().add_modifier(Modifier::BOLD))
            }
            LogRow::File(_, li) => {
                let l = &app.data.logs[*li];
                let state = if l.protected {
                    "protected"
                } else if l.rotated {
                    "rotated"
                } else {
                    "active"
                };
                Row::new(vec![
                    format!("    {}", l.path.rsplit('/').next().unwrap_or(&l.path)),
                    l.writer.clone().unwrap_or_default(),
                    human(l.bytes as i64),
                    state.to_string(),
                    String::new(),
                    crate::insight::age_text(l.mtime, now),
                ])
                .style(Style::default().fg(if l.rotated {
                    Color::DarkGray
                } else {
                    Color::Reset
                }))
            }
        })
        .collect();
    let total: u64 = app.data.logs.iter().map(|l| l.bytes).sum();
    let widths = [
        fit(
            rows.iter().map(|r| match r {
                LogRow::Group(gi) => groups[*gi].owner.chars().count() + 2,
                LogRow::File(_, li) => {
                    let p = &app.data.logs[*li].path;
                    p.rsplit('/').next().unwrap_or(p).chars().count() + 4
                }
            }),
            14,
            44,
        ),
        fit(
            rows.iter().map(|r| match r {
                LogRow::Group(gi) => groups[*gi].category.chars().count(),
                LogRow::File(_, li) => app.data.logs[*li]
                    .writer
                    .as_deref()
                    .map_or(0, |w| w.chars().count()),
            }),
            10,
            28,
        ),
        Constraint::Length(11),
        Constraint::Length(10),
        Constraint::Length(19),
        Constraint::Min(5),
    ];
    f.render_stateful_widget(
        Table::new(table_rows, widths)
            .header(hdr(&["log group / file", "kind / writer", "size", "files", "rotated", "changed"]))
            .block(Block::default().borders(Borders::ALL).title(format!(
                " Logs: {} in {} files, {} groups · journal {} · Enter opens a group · t truncate · r remove rotated · v vacuum journal ",
                human(total as i64),
                app.data.logs.len(),
                groups.len(),
                app.data.journal_bytes.map(|j| human(j as i64)).unwrap_or_else(|| "-".into())
            )))
            .row_highlight_style(hl()),
        parts[0],
        state,
    );
    let sel = app.sel[LOGS].min(rows.len().saturating_sub(1));
    let mut lines: Vec<Line> = Vec::new();
    match rows.get(sel) {
        Some(LogRow::Group(gi)) => {
            let g = &groups[*gi];
            lines.push(kv("group", format!("{} ({})", g.owner, g.category)));
            lines.push(kv(
                "size",
                format!(
                    "{} in {} files, {} of it rotated copies",
                    human(g.total as i64),
                    g.files.len(),
                    human(g.rotated as i64)
                ),
            ));
            let dirs: BTreeSet<&str> = g
                .files
                .iter()
                .map(|&i| {
                    app.data.logs[i]
                        .path
                        .rsplit_once('/')
                        .map_or("", |(d, _)| d)
                })
                .collect();
            lines.push(kv(
                "folders",
                dirs.into_iter().take(4).collect::<Vec<_>>().join("  "),
            ));
            let writers: BTreeSet<String> = g
                .files
                .iter()
                .filter_map(|&i| app.data.logs[i].writer.clone())
                .collect();
            lines.push(kv(
                "written by",
                if writers.is_empty() {
                    "no process has these open now".into()
                } else {
                    writers.into_iter().collect::<Vec<_>>().join(", ")
                },
            ));
            lines.push(
                Line::from("Enter to see its files · r remove its rotated copies")
                    .style(Style::default().fg(Color::DarkGray)),
            );
        }
        Some(LogRow::File(gi, li)) => {
            let l = &app.data.logs[*li];
            let g = &groups[*gi];
            lines.push(kv("file", l.path.clone()));
            lines.push(kv("belongs to", format!("{} ({})", g.owner, g.category)));
            lines.push(kv(
                "size",
                format!(
                    "{} · changed {} ago · {}",
                    human(l.bytes as i64),
                    crate::insight::age_text(l.mtime, now),
                    if l.rotated {
                        "rotated copy"
                    } else {
                        "active log"
                    }
                ),
            ));
            lines.push(kv(
                "writer",
                l.writer
                    .clone()
                    .unwrap_or_else(|| "no process has it open now".into()),
            ));
            lines.push(kv(
                "safety",
                if l.protected {
                    "security or accounting log: dux never touches it".into()
                } else if crate::cleanup::is_binary_log(std::path::Path::new(&l.path)) {
                    "binary journal: shrink with v (journalctl --vacuum-size)".into()
                } else if l.rotated {
                    "SAFE to remove (r)".to_string()
                } else {
                    "CAUTION: t truncates it in place and keeps the last 10 MiB aside".to_string()
                },
            ));
            lines.push(
                Line::from("last lines").style(Style::default().add_modifier(Modifier::BOLD)),
            );
            for t in tail_lines(&l.path, 5) {
                lines.push(Line::from(format!("  {t}")).style(Style::default().fg(Color::Gray)));
            }
        }
        None => lines.push(Line::from("No logs over 1 MiB were found.")),
    }
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title(" Details ")),
        parts[1],
    );
}

/// Truncate an active text log, keeping its last 10 MiB aside.
pub(crate) fn log_truncate_item(l: &LogFile) -> Result<Item, String> {
    if l.protected || l.rotated || crate::cleanup::is_binary_log(std::path::Path::new(&l.path)) {
        return Err("only active text logs can be truncated".into());
    }
    Ok(Item {
        level: 2,
        what: format!("truncate {} (keep its last 10 MiB aside)", l.path),
        action: Action::TailAndTruncate {
            path: l.path.clone().into(),
            keep: 10 << 20,
        },
        frees: l.bytes.saturating_sub(10 << 20),
        provenance: crate::cleanup::Provenance::Unprovenanced,
    })
}

/// Remove the rotated, unprotected, unopened copies among `logs`.
pub(crate) fn log_remove_items<'a>(
    logs: impl Iterator<Item = &'a LogFile>,
) -> Result<Vec<Item>, String> {
    let items: Vec<Item> = logs
        .filter(|l| l.rotated && !l.protected && l.writer.is_none())
        .map(|l| Item {
            level: 2,
            what: format!("remove rotated log {}", l.path),
            action: Action::Remove {
                path: l.path.clone().into(),
            },
            frees: l.bytes,
            provenance: crate::cleanup::Provenance::Unprovenanced,
        })
        .collect();
    if items.is_empty() {
        return Err("no removable rotated copies here".into());
    }
    Ok(items)
}

pub(crate) fn journal_item(journal: Option<u64>) -> Result<Item, String> {
    match journal.filter(|j| *j > 1 << 30) {
        Some(j) => Ok(Item {
            level: 1,
            what: format!(
                "shrink the systemd journal from {} to 1 GiB",
                human(j as i64)
            ),
            action: Action::Run {
                program: "journalctl".into(),
                args: vec!["--vacuum-size=1G".into()],
            },
            frees: j - (1 << 30),
            provenance: crate::cleanup::Provenance::Unprovenanced,
        }),
        None => Err("the journal is under 1 GiB".into()),
    }
}

fn log_action(app: &App, code: KeyCode) -> Result<Option<(Vec<Item>, bool)>, String> {
    let groups = log_groups(app);
    let rows = log_rows(app, &groups);
    let sel = rows.get(app.sel[LOGS]);
    match code {
        KeyCode::Char('t') => {
            let Some(LogRow::File(_, li)) = sel else {
                return Err("select a file (Enter opens a group)".into());
            };
            Ok(Some((vec![log_truncate_item(&app.data.logs[*li])?], false)))
        }
        KeyCode::Char('r') => {
            let files: Vec<usize> = match sel {
                Some(LogRow::Group(gi)) => groups[*gi].files.clone(),
                Some(LogRow::File(_, li)) => vec![*li],
                None => Vec::new(),
            };
            Ok(Some((
                log_remove_items(files.iter().map(|&i| &app.data.logs[i]))?,
                false,
            )))
        }
        KeyCode::Char('v') => Ok(Some((vec![journal_item(app.data.journal_bytes)?], false))),
        _ => Ok(None),
    }
}

// ------------------------------------------------------------- projects ----

/// Where a project lives: /home/<user>, /var/www, /srv, /opt, /root...
pub(crate) fn proj_location(path: &str) -> String {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match parts.as_slice() {
        ["home", u, ..] => format!("/home/{u}"),
        ["var", d, ..] => format!("/var/{d}"),
        [first, ..] => format!("/{first}"),
        [] => "/".into(),
    }
}

enum ProjRow {
    Group(String, Vec<usize>),
    Project(usize),
    /// Items under 1 MiB, folded into one row: (key, count, bytes).
    Small(String, usize, u64),
}

/// Projects and places smaller than this sit behind a "+N small" row.
pub(crate) const SMALL: u64 = 1 << 20;

fn proj_rows(app: &App) -> Vec<ProjRow> {
    let mut m: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, p) in app.data.projects.iter().enumerate() {
        m.entry(proj_location(&p.path)).or_default().push(i);
    }
    let total = |v: &[usize]| v.iter().map(|&i| app.data.projects[i].total).sum::<u64>();
    let mut groups: Vec<(String, Vec<usize>)> = m.into_iter().collect();
    groups.sort_by_key(|(_, v)| std::cmp::Reverse(total(v)));
    for (_, v) in groups.iter_mut() {
        v.sort_by_key(|&i| std::cmp::Reverse(app.data.projects[i].total));
    }
    let mut out = Vec::new();
    let (big, small): (Vec<_>, Vec<_>) = groups.into_iter().partition(|(_, v)| total(v) >= SMALL);
    let show_small = app.v.small_open.contains("places");
    for (k, v) in big
        .into_iter()
        .chain(small.iter().filter(|_| show_small).cloned())
    {
        let open = app.v.proj_open.contains(&k);
        if open {
            let (b, s): (Vec<usize>, Vec<usize>) = v
                .iter()
                .partition(|&&i| app.data.projects[i].total >= SMALL);
            out.push(ProjRow::Group(k.clone(), v));
            out.extend(b.into_iter().map(ProjRow::Project));
            let key = format!("in:{k}");
            if !s.is_empty() {
                if app.v.small_open.contains(&key) {
                    out.extend(s.into_iter().map(ProjRow::Project));
                } else {
                    let bytes = s.iter().map(|&i| app.data.projects[i].total).sum();
                    out.push(ProjRow::Small(key, s.len(), bytes));
                }
            }
        } else {
            out.push(ProjRow::Group(k, v));
        }
    }
    if !small.is_empty() && !show_small {
        let bytes = small.iter().map(|(_, v)| total(v)).sum();
        out.push(ProjRow::Small("places".into(), small.len(), bytes));
    }
    out
}

/// A column as wide as its widest cell, between `min` and `max`.
pub(crate) fn fit(cells: impl Iterator<Item = usize>, min: u16, max: u16) -> Constraint {
    Constraint::Length((cells.max().unwrap_or(0) as u16).clamp(min, max))
}

/// The cells of a "+N small" row: "+ 3 small projects", "under 1 MiB", size.
pub(crate) fn small_cells(n: usize, bytes: u64, what: &str) -> Vec<String> {
    vec![
        format!("  + {n} small {what}"),
        "each under 1 MiB".into(),
        human(bytes as i64),
    ]
}

pub(super) fn draw_projects(f: &mut Frame, app: &App, area: Rect, state: &mut TableState) {
    let now = crate::util::now_secs();
    let rows = proj_rows(app);
    let parts = Layout::vertical([Constraint::Min(6), Constraint::Length(9)]).split(area);
    let trows: Vec<Row> = rows
        .iter()
        .map(|r| match r {
            ProjRow::Group(k, v) => {
                let ps = || v.iter().map(|&i| &app.data.projects[i]);
                Row::new(vec![
                    format!(
                        "{} {k}",
                        if app.v.proj_open.contains(k) {
                            "▾"
                        } else {
                            "▸"
                        }
                    ),
                    if v.len() == 1 {
                        "1 project".to_string()
                    } else {
                        format!("{} projects", v.len())
                    },
                    human(ps().map(|p| p.total).sum::<u64>() as i64),
                    human(ps().map(|p| p.artifacts).sum::<u64>() as i64),
                    human(ps().map(|p| p.git).sum::<u64>() as i64),
                    String::new(),
                    String::new(),
                ])
                .style(Style::default().add_modifier(Modifier::BOLD))
            }
            ProjRow::Project(i) => {
                let p = &app.data.projects[*i];
                let idle = (now - p.last_activity).max(0) / 86_400;
                Row::new(vec![
                    format!("    {}", p.name),
                    p.type_label(),
                    human(p.total as i64),
                    human(p.artifacts as i64),
                    human(p.git as i64),
                    format!("{idle}d"),
                    // The place is on its group row: show the rest.
                    match p.path.strip_prefix(&proj_location(&p.path)) {
                        Some(r) if !r.is_empty() => format!("…{r}"),
                        _ => p.path.clone(),
                    },
                ])
                .style(Style::default().fg(
                    if p.artifacts > 100 << 20 && idle > 30 {
                        Color::Yellow
                    } else {
                        Color::Reset
                    },
                ))
            }
            ProjRow::Small(k, n, b) => Row::new(small_cells(
                *n,
                *b,
                if k == "places" { "places" } else { "projects" },
            ))
            .style(Style::default().fg(Color::DarkGray)),
        })
        .collect();
    let reclaim: u64 = app.data.projects.iter().map(|p| p.artifacts).sum();
    let places: BTreeSet<String> = app
        .data
        .projects
        .iter()
        .map(|p| proj_location(&p.path))
        .collect();
    let shown = || {
        rows.iter().filter_map(|r| match r {
            ProjRow::Project(i) => Some(&app.data.projects[*i]),
            _ => None,
        })
    };
    let widths = [
        fit(
            rows.iter().map(|r| match r {
                ProjRow::Group(k, _) => k.chars().count() + 2,
                ProjRow::Project(i) => app.data.projects[*i].name.chars().count() + 4,
                ProjRow::Small(..) => 0,
            }),
            12,
            40,
        ),
        fit(shown().map(|p| p.type_label().chars().count()), 12, 40),
        Constraint::Length(11),
        Constraint::Length(12),
        Constraint::Length(10),
        Constraint::Length(6),
        Constraint::Min(16),
    ];
    f.render_stateful_widget(
        Table::new(trows, widths)
            .header(hdr(&["project", "type", "total", "build/cache", "git", "idle", "path"]))
            .block(Block::default().borders(Borders::ALL).title(format!(
                " Projects: {} in {} places · {} rebuildable build output · Enter opens a place, then a project ",
                app.data.projects.len(),
                places.len(),
                human(reclaim as i64)
            )))
            .row_highlight_style(hl()),
        parts[0],
        state,
    );
    let lines: Vec<Line> = match rows.get(app.sel[PROJECTS]) {
        Some(ProjRow::Project(i)) => {
            let p = &app.data.projects[*i];
            let mut v = vec![
                kv("project", format!("{} · {}", p.name, p.type_label())),
                kv(
                    "about",
                    if p.description.is_empty() {
                        "-".into()
                    } else {
                        p.description.clone()
                    },
                ),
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
                        "source {} · build output {} · git {}",
                        human(p.source() as i64),
                        human(p.artifacts as i64),
                        human(p.git as i64)
                    ),
                ),
            ];
            let top: Vec<String> = p
                .artifact_dirs
                .iter()
                .take(3)
                .map(|(d, b)| {
                    format!(
                        "{} {}",
                        d.strip_prefix(&p.path).unwrap_or(d).trim_start_matches('/'),
                        human(*b as i64)
                    )
                })
                .collect();
            v.push(kv(
                "cleanable",
                if top.is_empty() {
                    "nothing".into()
                } else {
                    top.join(" · ")
                },
            ));
            v
        }
        Some(ProjRow::Group(k, v)) => vec![
            kv("place", k.clone()),
            kv(
                "projects",
                v.iter()
                    .map(|&i| app.data.projects[i].name.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        ],
        Some(ProjRow::Small(..)) => vec![Line::from(
            "Places and projects under 1 MiB are folded into this row. Enter shows them.",
        )],
        None => vec![Line::from("No projects found.")],
    };
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .block(Block::default().borders(Borders::ALL).title(" Details ")),
        parts[1],
    );
}

// ------------------------------------------------------------- overview ----

/// One group on the Overview: (screen, name, bytes, what is biggest in it).
pub(super) struct GroupRow {
    pub screen: usize,
    pub name: &'static str,
    pub bytes: u64,
    pub biggest: String,
}

fn docker_total(r: &Report) -> u64 {
    r.images_total() + r.writable_total() + r.logs_total() + r.volumes_total() + r.build_cache
}

/// The groups of view 3 with their sizes, biggest first.
pub(super) fn overview_rows(app: &App) -> Vec<GroupRow> {
    let mut v = Vec::new();
    match &app.data.docker {
        Some(r) => {
            let unused: u64 = r.unused_volumes().map(|x| x.size).sum();
            v.push(GroupRow {
                screen: DOCKER,
                name: "Docker",
                bytes: docker_total(r),
                biggest: format!(
                    "images {} · volumes {} ({} unused) · build cache {}",
                    human(r.images_total() as i64),
                    human(r.volumes_total() as i64),
                    human(unused as i64),
                    human(r.build_cache as i64)
                ),
            });
        }
        None => v.push(GroupRow {
            screen: DOCKER,
            name: "Docker",
            bytes: 0,
            biggest: "Docker or Podman not found".into(),
        }),
    }
    let mut places: BTreeMap<String, u64> = BTreeMap::new();
    for p in &app.data.projects {
        *places.entry(proj_location(&p.path)).or_default() += p.total;
    }
    let mut places: Vec<(String, u64)> = places.into_iter().collect();
    places.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
    let build: u64 = app.data.projects.iter().map(|p| p.artifacts).sum();
    v.push(GroupRow {
        screen: PROJECTS,
        name: "Projects",
        bytes: app.data.projects.iter().map(|p| p.total).sum(),
        biggest: format!(
            "{} places; biggest {} · {} rebuildable build output",
            places.len(),
            places
                .iter()
                .take(2)
                .map(|(k, b)| format!("{k} {}", human(*b as i64)))
                .collect::<Vec<_>>()
                .join(", "),
            human(build as i64)
        ),
    });
    v.push(GroupRow {
        screen: SERVICES,
        name: "Services",
        bytes: app.data.services.iter().map(|s| s.total).sum(),
        biggest: app
            .data
            .services
            .iter()
            .take(3)
            .map(|s| format!("{} {}", s.name, human(s.total as i64)))
            .collect::<Vec<_>>()
            .join(", "),
    });
    let groups = log_groups(app);
    v.push(GroupRow {
        screen: LOGS,
        name: "Logs",
        bytes: app.data.logs.iter().map(|l| l.bytes).sum(),
        biggest: groups
            .iter()
            .take(3)
            .map(|g| format!("{} {}", g.owner, human(g.total as i64)))
            .collect::<Vec<_>>()
            .join(", "),
    });
    v.sort_by_key(|g| std::cmp::Reverse(g.bytes));
    v
}

/// Space the Services group counts that Docker counts too: service data
/// folders inside Docker's or containerd's data roots.
pub(super) fn docker_in_services(app: &App) -> u64 {
    let Some(r) = &app.data.docker else {
        return 0;
    };
    let roots = [r.root_dir.trim_end_matches('/'), "/var/lib/containerd"];
    app.data
        .services
        .iter()
        .flat_map(|s| s.folders.iter())
        .filter(|(p, _)| {
            roots
                .iter()
                .any(|root| !root.is_empty() && (p == root || p.starts_with(&format!("{root}/"))))
        })
        .map(|(_, b)| b)
        .sum()
}

pub(super) fn draw_overview(f: &mut Frame, app: &App, area: Rect, state: &mut TableState) {
    let rows = overview_rows(app);
    let used = app
        .data
        .disks
        .iter()
        .find(|d| d.path == app.root)
        .map(|d| d.usage.used)
        .unwrap_or(0);
    let parts = Layout::vertical([Constraint::Min(6), Constraint::Length(6)]).split(area);
    let trows: Vec<Row> = rows
        .iter()
        .map(|g| {
            let key = match g.screen {
                DOCKER => "d",
                PROJECTS => "p",
                SERVICES => "s",
                _ => "l",
            };
            Row::new(vec![
                format!("{key}  {}", g.name),
                human(g.bytes as i64),
                if used > 0 {
                    format!("{:>5.1}%", g.bytes as f64 * 100.0 / used as f64)
                } else {
                    String::new()
                },
                g.biggest.clone(),
            ])
        })
        .collect();
    f.render_stateful_widget(
        Table::new(
            trows,
            [
                Constraint::Length(14),
                Constraint::Length(11),
                Constraint::Length(8),
                Constraint::Min(20),
            ],
        )
        .header(hdr(&["group", "size", "of used", "biggest in it"]))
        .block(Block::default().borders(Borders::ALL).title(format!(
            " Usage by group on {} ({} used) · Enter or the letter opens a group ",
            app.root,
            human(used as i64)
        )))
        .row_highlight_style(hl()),
        parts[0],
        state,
    );
    let mut lines = vec![Line::from(
        "Groups overlap, so they do not add up to the disk: a project's logs are also under Logs, a service's data folders may hold Docker's data.",
    )];
    let both = docker_in_services(app);
    if both > 0 {
        lines.push(Line::from(format!(
            "{} of the Services total is Docker's and containerd's data, which Docker counts too.",
            human(both as i64)
        )));
    }
    lines.push(
        Line::from("Everything else on the disk: 1 Disk usage. What can be cleaned: 4 Cleanup.")
            .style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: true }).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" About these numbers "),
        ),
        parts[1],
    );
}

// -------------------------------------------------------------- history ----

pub(crate) struct HistoryRow {
    pub t: i64,
    pub ok: Option<bool>,
    pub what: String,
    pub bytes: i64,
    pub note: String,
}

pub(crate) fn load_history() -> Vec<HistoryRow> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(crate::cleanup::AUDIT_LOG) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(1 << 20)));
    let mut text = String::new();
    let _ = f.take(1 << 20).read_to_string(&mut text);
    let mut v: Vec<HistoryRow> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .map(|x| {
            if let Some(job) = x["job"].as_str() {
                HistoryRow {
                    t: x["t"].as_i64().unwrap_or(0),
                    ok: None,
                    what: format!(
                        "== {job}: {} done, {} failed",
                        x["applied"].as_u64().unwrap_or(0),
                        x["failed"].as_u64().unwrap_or(0)
                    ),
                    bytes: x["freed_measured"].as_i64().unwrap_or(0),
                    note: format!("measured · {:.1}s", x["seconds"].as_f64().unwrap_or(0.0)),
                }
            } else {
                HistoryRow {
                    t: x["t"].as_i64().unwrap_or(0),
                    ok: x["ok"].as_bool(),
                    what: x["what"].as_str().unwrap_or("").to_string(),
                    bytes: x["frees"].as_i64().unwrap_or(0),
                    note: x["error"].as_str().unwrap_or("").to_string(),
                }
            }
        })
        .collect();
    v.reverse();
    v
}

pub(super) fn draw_history(f: &mut Frame, app: &mut App, area: Rect, state: &mut TableState) {
    if app.v.history_at.is_none_or(|t| t.elapsed().as_secs() >= 5) {
        app.v.history = load_history();
        app.v.history_at = Some(Instant::now());
    }
    let now = crate::util::now_secs();
    let freed: i64 = app
        .v
        .history
        .iter()
        .filter(|h| h.ok.is_none())
        .map(|h| h.bytes)
        .sum();
    let rows: Vec<Row> = app
        .v
        .history
        .iter()
        .map(|h| {
            let (mark, c) = match h.ok {
                Some(true) => ("done", Color::Green),
                Some(false) => ("FAILED", Color::Red),
                None => ("batch", Color::Cyan),
            };
            Row::new(vec![
                format!("{} ago", crate::insight::age_text(h.t, now)),
                mark.to_string(),
                // A step records what it was expected to free; a batch line
                // records what was measured on disk.
                if h.ok.is_none() {
                    format!("{} measured", human(h.bytes))
                } else {
                    format!("~{} expected", human(h.bytes))
                },
                h.what.clone(),
                h.note.clone(),
            ])
            .style(Style::default().fg(c))
        })
        .collect();
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(10),
                Constraint::Length(7),
                Constraint::Length(22),
                Constraint::Percentage(50),
                Constraint::Min(10),
            ],
        )
        .header(hdr(&["when", "result", "freed", "action", "note"]))
        .block(Block::default().borders(Borders::ALL).title(format!(
            " History: every action dux took ({}) · batches freed {} measured on disk ",
            crate::cleanup::AUDIT_LOG,
            human(freed)
        )))
        .row_highlight_style(hl()),
        area,
        state,
    );
}

// ----------------------------------------------------------------- keys ----

pub(super) fn rows(app: &App) -> usize {
    match app.tab {
        DOCKER => app
            .data
            .docker
            .as_ref()
            .map_or(0, |r| docker_rows(r, app.v.dsub)),
        LOGS => log_rows(app, &log_groups(app)).len(),
        PROJECTS => proj_rows(app).len(),
        OVERVIEW => overview_rows(app).len(),
        HISTORY => app.v.history.len(),
        _ => 0,
    }
}

/// Open a confirmation for these items (RISKY ones need D).
fn confirm(app: &mut App, items: Vec<Item>, force_risky: bool) {
    let risky = force_risky
        || items
            .iter()
            .any(|i| crate::fix::assess(i.clone()).safety == Safety::Risky);
    let bytes = items.iter().map(|i| i.frees).sum();
    let cautions: Vec<String> = items
        .iter()
        .map(|i| crate::fix::assess(i.clone()))
        .filter(|s| s.safety == Safety::Risky)
        .map(|s| format!("{}: {} Undo: {}", s.title, s.why, s.undo))
        .collect();
    app.overlay = Overlay::ApplyFixes {
        items,
        bytes,
        risky,
        cautions,
    };
}

/// Keys for the organised views. Returns true when the key was handled.
pub(super) fn key(app: &mut App, code: KeyCode) -> bool {
    // While a scan runs the view is hidden and its data is about to be
    // replaced: no actions until it finishes.
    if app.loading
        && matches!(app.tab, DOCKER | LOGS | PROJECTS)
        && matches!(
            code,
            KeyCode::Char('t' | 'x' | 'b' | 'r' | 'v' | 'u' | 'A' | 'a') | KeyCode::Enter
        )
    {
        app.message = "Scanning; actions are available when the scan finishes.".into();
        return true;
    }
    match app.tab {
        DOCKER => {
            let Some(r) = app.data.docker.clone() else {
                return false;
            };
            if app.v.ddetail.is_some() {
                match code {
                    KeyCode::Esc | KeyCode::Backspace | KeyCode::Left => app.v.ddetail = None,
                    KeyCode::Char('t' | 'x' | 'b') => {
                        let (sub, key) = app.v.ddetail.clone().unwrap_or_default();
                        match docker_index(&r, sub, &key) {
                            Some(i) => run_or_say(app, docker_action(&r, sub, i, code)),
                            None => app.message = format!("{key} is no longer there; nothing done"),
                        }
                    }
                    _ => {}
                }
                return true;
            }
            match code {
                KeyCode::Char(' ') if app.v.dsub == D_IMAGES => {
                    if !r.images.is_empty() {
                        let i = app.sel[DOCKER].min(r.images.len() - 1);
                        let k = image_pick_key(&r.images[i]);
                        if image_in_use(&r, i) {
                            app.message = format!(
                                "{} is in use by a container — only unused images can be removed",
                                r.images[i].name
                            );
                        } else {
                            if app.v.img_picks.contains(&k) {
                                app.v.img_picks.remove(&k);
                            } else {
                                app.v.img_picks.insert(k);
                            }
                            app.sel[DOCKER] = (i + 1).min(r.images.len() - 1);
                        }
                    }
                    true
                }
                KeyCode::Char('a') if app.v.dsub == D_IMAGES => {
                    let u = unused_image_indices(&r);
                    let all_on = !u.is_empty()
                        && u.iter()
                            .all(|&i| app.v.img_picks.contains(&image_pick_key(&r.images[i])));
                    if all_on {
                        app.v.img_picks.clear();
                        app.message = "Image selection cleared.".into();
                    } else {
                        for &i in &u {
                            app.v.img_picks.insert(image_pick_key(&r.images[i]));
                        }
                        app.message = format!(
                            "Picked {} unused image(s) — press A to remove them (asks confirmation) or c to clear.",
                            u.len()
                        );
                    }
                    true
                }
                KeyCode::Char('c') if app.v.dsub == D_IMAGES => {
                    app.v.img_picks.clear();
                    app.message = "Image selection cleared.".into();
                    true
                }
                KeyCode::Char('u') if app.v.dsub == D_IMAGES => {
                    let u = unused_image_indices(&r);
                    if u.is_empty() {
                        app.message =
                            "No unused images right now: every image is used by a container."
                                .into();
                    } else {
                        let items = image_items_for_indices(&r, &u);
                        confirm(app, items, false);
                    }
                    true
                }
                KeyCode::Char('A') if app.v.dsub == D_IMAGES => {
                    let items = image_picked_items(&r, &app.v.img_picks);
                    if items.is_empty() {
                        app.message =
                            "No unused images picked. Press Space on rows, or a to pick all unused."
                                .into();
                    } else {
                        app.v.img_picks.clear();
                        confirm(app, items, false);
                    }
                    true
                }
                KeyCode::Right | KeyCode::Left => {
                    let n = DSUB.len();
                    app.v.dsel[app.v.dsub] = app.sel[DOCKER];
                    app.v.dsub = if code == KeyCode::Right {
                        (app.v.dsub + 1) % n
                    } else {
                        (app.v.dsub + n - 1) % n
                    };
                    app.sel[DOCKER] = app.v.dsel[app.v.dsub];
                    true
                }
                KeyCode::Enter if app.v.dsub != D_OVERVIEW && app.v.dsub != D_STORAGE => {
                    if let Some(k) = docker_key(&r, app.v.dsub, app.sel[DOCKER]) {
                        load_inside(app, &r, app.v.dsub, &k);
                        app.v.ddetail = Some((app.v.dsub, k));
                    }
                    true
                }
                KeyCode::Char('t' | 'x' | 'b') => {
                    run_or_say(app, docker_action(&r, app.v.dsub, app.sel[DOCKER], code));
                    true
                }
                _ => false,
            }
        }
        LOGS => match code {
            KeyCode::Enter | KeyCode::Char(' ') => {
                let groups = log_groups(app);
                let rows = log_rows(app, &groups);
                let gi = match rows.get(app.sel[LOGS]) {
                    Some(LogRow::Group(gi)) | Some(LogRow::File(gi, _)) => Some(*gi),
                    None => None,
                };
                if let Some(gi) = gi {
                    let k = groups[gi].key.clone();
                    if !app.v.log_open.remove(&k) {
                        app.v.log_open.insert(k);
                    }
                    // Keep the cursor on the group row.
                    let rows = log_rows(app, &groups);
                    app.sel[LOGS] = rows
                        .iter()
                        .position(|r| matches!(r, LogRow::Group(g) if *g == gi))
                        .unwrap_or(0);
                }
                true
            }
            KeyCode::Char('t' | 'r' | 'v') => {
                let a = log_action(app, code);
                run_or_say(app, a);
                true
            }
            _ => false,
        },
        PROJECTS => match code {
            KeyCode::Enter | KeyCode::Right | KeyCode::Char(' ') => {
                match proj_rows(app).get(app.sel[PROJECTS]) {
                    Some(ProjRow::Group(k, _)) => {
                        let k = k.clone();
                        if !app.v.proj_open.remove(&k) {
                            app.v.proj_open.insert(k);
                        }
                    }
                    Some(ProjRow::Small(k, ..)) => {
                        let k = k.clone();
                        app.v.small_open.insert(k);
                    }
                    Some(ProjRow::Project(i)) if code != KeyCode::Char(' ') => {
                        let i = *i;
                        app.open_project(i);
                    }
                    _ => {}
                }
                true
            }
            _ => false,
        },
        _ => false,
    }
}

fn run_or_say(app: &mut App, a: Result<Option<(Vec<Item>, bool)>, String>) {
    match a {
        Ok(Some((items, risky))) => confirm(app, items, risky),
        Ok(None) => {}
        Err(e) => app.message = e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(path: &str) -> LogFile {
        LogFile {
            path: path.into(),
            bytes: 1,
            mtime: 0,
            kind: crate::insight::classify_log(path),
            rotated: false,
            protected: false,
            per_min: None,
            writer: None,
            service: None,
            container: None,
        }
    }

    /// Runs real docker commands on throwaway `duxtest-*` resources. Only
    /// on a test host: `cargo test -- --ignored docker_actions_live`.
    #[test]
    #[ignore]
    fn docker_actions_live() {
        let sh = |c: &str| {
            let o = std::process::Command::new("sh")
                .args(["-c", c])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let base =
            sh("docker image ls --format '{{.Repository}}:{{.Tag}}' | grep -m1 -E 'alpine' ");
        assert!(!base.is_empty(), "needs a local alpine-based image");
        sh("docker rm -f duxtest-stopped duxtest-running duxtest-log >/dev/null 2>&1; docker volume rm duxtest-vol >/dev/null 2>&1; docker image rm duxtest-img:1 >/dev/null 2>&1");
        sh(&format!(
            "docker create --name duxtest-stopped {base} true >/dev/null"
        ));
        sh(&format!(
            "docker run -d --name duxtest-running --entrypoint sleep {base} 300 >/dev/null"
        ));
        sh(&format!("docker run --name duxtest-log --entrypoint sh {base} -c 'head -c 24000000 /dev/urandom | base64' >/dev/null"));
        sh(&format!("docker tag {base} duxtest-img:1"));
        sh("docker volume create duxtest-vol >/dev/null");
        let r = crate::docker::collect().unwrap();
        let ci = |n: &str| r.containers.iter().position(|c| c.name == n).unwrap();
        let run = |items: Vec<Item>| {
            for i in &items {
                crate::cleanup::apply(i).unwrap_or_else(|e| panic!("{}: {e:#}", i.what));
            }
        };
        // Truncate a big container log.
        let log = &r.containers[ci("duxtest-log")];
        assert!(log.log_bytes > 10 << 20, "log {}", log.log_bytes);
        let (items, risky) = docker_action(&r, D_CONTAINERS, ci("duxtest-log"), KeyCode::Char('t'))
            .unwrap()
            .unwrap();
        assert!(!risky);
        run(items);
        assert_eq!(
            std::fs::metadata(&log.log_path).unwrap().len(),
            0,
            "log truncated"
        );
        // A running container is refused; a stopped one is removed.
        assert!(
            docker_action(&r, D_CONTAINERS, ci("duxtest-running"), KeyCode::Char('x')).is_err()
        );
        let (items, _) = docker_action(&r, D_CONTAINERS, ci("duxtest-stopped"), KeyCode::Char('x'))
            .unwrap()
            .unwrap();
        run(items);
        assert!(
            sh("docker ps -a --format '{{.Names}}' | grep -x duxtest-stopped || true").is_empty()
        );
        // The extra tag of a used image is removable; the base image is not.
        let ii = |n: &str| r.images.iter().position(|i| i.name == n);
        // Docker may count containers per image ID, so the extra tag can be
        // refused as "in use" (conservative); if offered, only the tag goes.
        if let Some(Ok(Some((items, _)))) =
            ii("duxtest-img:1").map(|i| docker_action(&r, D_IMAGES, i, KeyCode::Char('x')))
        {
            run(items);
            assert!(sh("docker image ls --format '{{.Repository}}:{{.Tag}}' | grep -x duxtest-img:1 || true").is_empty());
            assert!(!sh(&format!("docker image ls --format '{{{{.Repository}}}}:{{{{.Tag}}}}' | grep -x '{base}' || true")).is_empty(), "the base tag must survive");
        }
        if let Some(b) = ii(&base) {
            assert!(
                docker_action(&r, D_IMAGES, b, KeyCode::Char('x')).is_err(),
                "image in use is refused"
            );
        }
        // An unused volume is removable, and marked RISKY.
        let vi = r
            .volumes
            .iter()
            .position(|v| v.name == "duxtest-vol")
            .unwrap();
        let (items, risky) = docker_action(&r, D_VOLUMES, vi, KeyCode::Char('x'))
            .unwrap()
            .unwrap();
        assert!(risky);
        run(items);
        assert!(sh("docker volume ls -q | grep -x duxtest-vol || true").is_empty());
        sh("docker rm -f duxtest-running duxtest-log >/dev/null 2>&1; docker image rm duxtest-img:1 >/dev/null 2>&1");
    }

    #[test]
    fn a_job_runs_each_step_measures_and_finishes() {
        let d = std::env::temp_dir().join(format!("dux-job-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("old.log.1");
        std::fs::write(&f, vec![7u8; 4 << 20]).unwrap();
        let items = vec![
            Item {
                level: 2,
                what: "remove a test file".into(),
                action: Action::Remove { path: f.clone() },
                frees: 4 << 20,
                provenance: crate::cleanup::Provenance::Unprovenanced,
            },
            Item {
                level: 2,
                what: "remove a missing file".into(),
                action: Action::Remove {
                    path: d.join("missing"),
                },
                frees: 1,
                provenance: crate::cleanup::Provenance::Unprovenanced,
            },
        ];
        assert_eq!(
            fs_of(&items[0], None),
            d.to_string_lossy(),
            "measured on the folder"
        );
        let mut j = Job::start("test".into(), items, None);
        for _ in 0..200 {
            j.poll();
            if j.done() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(j.done());
        assert!(matches!(j.steps[0], Step::Done(_)), "{:?}", j.steps[0]);
        assert!(matches!(j.steps[1], Step::Failed(_)), "{:?}", j.steps[1]);
        assert!(!f.exists());
        let (ok, failed, _) = j.counts();
        assert_eq!((ok, failed), (1, 1));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn logs_are_attributed_to_what_they_belong_to() {
        let p = vec![];
        assert_eq!(
            log_owner(&log("/var/log/nginx/access.log"), &p),
            ("Web server", "nginx".into())
        );
        assert_eq!(
            log_owner(&log("/var/log/syslog.1"), &p),
            ("Operating system", "syslog".into())
        );
        assert_eq!(
            log_owner(&log("/var/log/postgresql/postgresql-16-main.log"), &p).0,
            "Database"
        );
        assert_eq!(
            log_owner(&log("/var/log/journal/abc/system.journal"), &p).0,
            "Journal"
        );
        assert_eq!(
            log_owner(&log("/var/log/xgs/agent.log"), &p),
            ("App", "xgs".into())
        );
        assert_eq!(
            log_owner(&log("/opt/forgejo/log/gitea.log"), &p),
            ("App", "forgejo".into())
        );
        assert_eq!(
            log_owner(&log("/root/.pm2/logs/api-out__2026-11-20.log"), &p),
            ("pm2", "api".into())
        );
        let mut svc = log("/srv/shop/logs/app.log");
        svc.service = Some("shop.service".into());
        assert_eq!(log_owner(&svc, &p), ("App", "shop".into()));
        let mut dn = log("/var/www/api/logs/x.log");
        dn.writer = Some("42 dotnet".into());
        dn.service = Some("kestrel-api.service".into());
        assert_eq!(log_owner(&dn, &p), (".NET", "kestrel-api".into()));
        assert_eq!(proj_location("/home/alice/code/app"), "/home/alice");
        assert_eq!(proj_location("/srv/x"), "/srv");
    }

    fn fixture_image_report() -> Report {
        let mk = |name: &str, id: &str, u: u64| crate::docker::Image {
            name: name.into(),
            id: id.into(),
            unique: u,
            size: u,
            runtime: "docker",
            ..Default::default()
        };
        // Two untagged images with the SAME name "<none>:<none>" must never collide.
        let imgs = vec![
            mk("repo/used:1", "sha256:used", 500),
            mk("<none>:<none>", "sha256:u1", 100),
            mk("<none>:<none>", "sha256:u2", 200),
            mk("repo/old:2", "sha256:old", 300),
        ];
        let containers = vec![crate::docker::Container {
            name: "running-c".into(),
            image: "repo/used:1".into(),
            image_id: "sha256:used".into(),
            state: "running".into(),
            runtime: "docker",
            ..Default::default()
        }];
        Report {
            images: imgs,
            containers,
            ..Default::default()
        }
    }

    #[test]
    fn job_settle_never_waits_long_on_fluctuating_filesystem() {
        use std::cell::Cell;
        // Free space never repeats between reads (simulates busy host writes).
        let counter = Cell::new(0u64);
        let t0 = Instant::now();
        let _ = settle_once_with(
            || {
                counter.set(counter.get() + 1);
                counter.get() * 4096
            },
            0,
            Duration::from_millis(250),
        );
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(600),
            "settle capped by max_wait, took {elapsed:?}"
        );
        // Zero wait budget -> returns immediately (per-step behavior has no loop at all).
        let t1 = Instant::now();
        let _ = settle_once_with(|| 100, 50, Duration::ZERO);
        assert!(t1.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn docker_images_multi_pick_and_bulk_unused_keys() {
        let r = fixture_image_report();
        let u = unused_image_indices(&r);
        assert_eq!(u, vec![1, 2, 3], "in-use image 0 never offered in bulk");
        // Per-image removal items only target unused images, non-risky confirm.
        let items = image_items_for_indices(&r, &[0, 1, 3]);
        assert_eq!(items.len(), 2, "in-use index 0 skipped even if passed");
        let mut all_u = image_items_for_indices(&r, &u);
        assert_eq!(all_u.len(), 3);

        // Full UI key dispatch (through ui::key, including group-letter routing).
        let mut app = App::new("/");
        app.loading = false;
        app.tab = DOCKER;
        app.v.dsub = D_IMAGES;
        app.data.docker = Some(r.clone());
        app.sel[DOCKER] = 1;

        // Space picks row 1 and advances cursor to row 2; does NOT switch group tab.
        assert!(!crate::ui::key(
            &mut app,
            KeyCode::Char(' '),
            crossterm::event::KeyModifiers::NONE
        ));
        assert_eq!(app.tab, DOCKER);
        assert_eq!(app.v.img_picks.len(), 1);
        assert_eq!(app.sel[DOCKER], 2);

        // Space on used row 0 refuses and does not pick.
        app.sel[DOCKER] = 0;
        crate::ui::key(
            &mut app,
            KeyCode::Char(' '),
            crossterm::event::KeyModifiers::NONE,
        );
        assert_eq!(app.v.img_picks.len(), 1);
        assert!(app.message.contains("in use by a container"));

        // `a` picks all unused (3 unique entries even with two <none> names).
        crate::ui::key(
            &mut app,
            KeyCode::Char('a'),
            crossterm::event::KeyModifiers::NONE,
        );
        assert_eq!(app.v.img_picks.len(), 3);
        assert_eq!(app.tab, DOCKER);

        // `A` applies picked -> confirmation overlay with 3 items; no action runs yet.
        crate::ui::key(
            &mut app,
            KeyCode::Char('A'),
            crossterm::event::KeyModifiers::NONE,
        );
        assert!(
            app.v.img_picks.is_empty(),
            "picks cleared once confirm opens"
        );
        match &app.overlay {
            Overlay::ApplyFixes { items, risky, .. } => {
                assert_eq!(items.len(), 3);
                assert!(!*risky);
            }
            other => panic!("expected ApplyFixes confirm overlay, got {other:?}"),
        }
        app.overlay = Overlay::None;

        // `u` from main page removes ALL unused -> single confirmation overlay with 3 items.
        crate::ui::key(
            &mut app,
            KeyCode::Char('u'),
            crossterm::event::KeyModifiers::NONE,
        );
        match &app.overlay {
            Overlay::ApplyFixes { items, .. } => assert_eq!(items.len(), 3),
            other => panic!("expected ApplyFixes for u, got {other:?}"),
        }
        // Escape cancels overlay with zero items applied.
        crate::ui::key(&mut app, KeyCode::Esc, crossterm::event::KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::None));

        all_u.clear();
    }

    #[test]
    fn docker_images_render_banner_and_pick_marks() {
        use ratatui::{backend::TestBackend, Terminal};
        let r = fixture_image_report();
        let mut app = App::new("/");
        app.loading = false;
        app.tab = DOCKER;
        app.v.dsub = D_IMAGES;
        app.data.docker = Some(r);
        app.v
            .img_picks
            .insert(image_pick_key(&app.data.docker.as_ref().unwrap().images[1]));
        let mut term = Terminal::new(TestBackend::new(130, 35)).unwrap();
        term.draw(|f| {
            super::draw_docker(
                f,
                &app,
                f.area(),
                &mut ratatui::widgets::TableState::default(),
            )
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut text = String::new();
        for y in 0..35 {
            for x in 0..130 {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("Bulk image cleanup"), "{text}");
        assert!(text.contains("remove ALL unused"), "{text}");
        assert!(text.contains("[x]"), "picked row checkbox shown: {text}");
        assert!(text.contains("apply picked"), "{text}");
    }
}
