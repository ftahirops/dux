//! The organised views of `dux ui`: Docker (stacks, containers, images,
//! volumes, logs, storage, each with a detail page and actions), Logs grouped
//! by what they belong to, Projects grouped by folder, the Overview cards,
//! the action runner with live progress, and the History of every action
//! dux took. Every screen is drawn with the shared panel language of
//! `widgets` and the colours of `theme`.

use super::{
    detail_panel,
    layout::Class,
    note_panel, pct_of, render_list,
    theme::t,
    widgets::{self, bar_spans, col, framed, kv, panel, tx, Cx, Hit, List},
    App, ListView, Overlay, DOCKER, DUPES, HISTORY, LOGS, OVERVIEW, PROJECTS, SERVICES,
};
use crate::cleanup::{Action, Item};
use crate::docker::{Report, Stack};
use crate::fix::Safety;
use crate::insight::{LogFile, LogKind, Project};
use crate::util::human;
use crossterm::event::KeyCode;
use ratatui::{
    prelude::*,
    widgets::{Block, Clear, Padding, Paragraph, Wrap},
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
    /// Picked stopped containers (`runtime\tid\tname`), unused volumes
    /// (`runtime\tname`) and log files (by path) for the bulk actions.
    pub ctr_picks: BTreeSet<String>,
    pub vol_picks: BTreeSet<String>,
    pub log_picks: BTreeSet<String>,
    /// Expanded log groups and project groups (by key); everything starts
    /// folded with its total.
    log_open: BTreeSet<String>,
    proj_open: BTreeSet<String>,
    /// Picked projects (by path) for cleaning their build output at once.
    pub proj_picks: BTreeSet<String>,
    /// Opened "+N small" rows (by key).
    small_open: BTreeSet<String>,
    pub job: Option<Job>,
    /// "What's inside" a container's writable layer or a volume, by
    /// resource name, computed when its detail page opens.
    inside: BTreeMap<String, Result<Vec<(String, u64)>, String>>,
    pub(super) history: Vec<HistoryRow>,
    pub(super) history_at: Option<Instant>,
    /// Ids now in quarantine (History restores these with u).
    pub(super) q_ids: BTreeSet<String>,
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
    /// The quarantine id of each step that was moved there (dux undo).
    pub quarantined: Vec<Option<String>>,
    rx: Receiver<(usize, Step, Option<String>)>,
    started: Instant,
    finished: Option<Instant>,
}

/// The filesystem an action frees space on, for measuring it.
fn fs_of(item: &Item, docker_root: Option<&str>) -> String {
    let p = match &item.action {
        Action::Remove { path }
        | Action::TailAndTruncate { path, .. }
        | Action::RemoveTree { path }
        | Action::RemovePicked { path, .. }
        | Action::RemoveDuplicate { path, .. } => {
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
        Action::Log(op) => op
            .path()
            .parent()
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| "/".into()),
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
    #[cfg(test)]
    pub fn start(title: String, items: Vec<Item>, docker_root: Option<String>) -> Job {
        let plans = items
            .iter()
            .map(|i| (crate::quarantine::default_rating(i), false))
            .collect();
        Job::start_with(title, items, docker_root, plans)
    }

    /// As `start`, with each item's rating and whether to delete it now
    /// instead of quarantining it (`p` in the confirmation). An item that
    /// cannot be quarantined is not deleted: its step says why.
    pub fn start_with(
        title: String,
        items: Vec<Item>,
        docker_root: Option<String>,
        plans: Vec<(Safety, bool)>,
    ) -> Job {
        let (tx, rx) = channel();
        let work = items.clone();
        let t = title.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            let (mut ok, mut failed) = (0u64, 0u64);
            let mut first_avail: BTreeMap<String, u64> = BTreeMap::new();
            for (i, item) in work.iter().enumerate() {
                let _ = tx.send((i, Step::Running, None));
                let fs = fs_of(item, docker_root.as_deref());
                let before = avail(&fs);
                first_avail.entry(fs.clone()).or_insert(before);
                let (rating, now) = plans
                    .get(i)
                    .copied()
                    .unwrap_or((crate::quarantine::default_rating(item), false));
                let mut o = crate::quarantine::Opts {
                    rating,
                    no_quarantine: now,
                    fallback: crate::quarantine::Fallback::Refuse,
                };
                let mut qid = None;
                let step = match crate::quarantine::apply(item, &mut o) {
                    Ok(d) => {
                        if let crate::quarantine::Done::Quarantined(id) = d {
                            qid = Some(id);
                        }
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
                let _ = tx.send((i, step, qid));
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
            quarantined: vec![None; items.len()],
            items,
            rx,
            started: Instant::now(),
            finished: None,
        }
    }

    /// A finished job with these results, for tests of what follows one.
    #[cfg(test)]
    pub(crate) fn finished(items: Vec<Item>, steps: Vec<Step>) -> Job {
        let (_tx, rx) = channel();
        Job {
            title: "test".into(),
            quarantined: vec![None; items.len()],
            items,
            steps,
            rx,
            started: Instant::now(),
            finished: Some(Instant::now()),
        }
    }

    pub fn poll(&mut self) {
        while let Ok((i, s, q)) = self.rx.try_recv() {
            if let Some(slot) = self.steps.get_mut(i) {
                *slot = s;
            }
            if let (Some(slot), Some(q)) = (self.quarantined.get_mut(i), q) {
                *slot = Some(q);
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

/// The progress window of a running job: a modal box over everything.
pub(super) fn draw_job(f: &mut Frame, app: &App, area: Rect) {
    let Some(job) = &app.v.job else { return };
    let w = area.width.saturating_sub(8).clamp(1, 120).min(area.width);
    let want = u16::try_from(job.items.len() + 8)
        .unwrap_or(u16::MAX)
        .max(10);
    let h = want
        .min(area.height.saturating_sub(2))
        .max(1)
        .min(area.height);
    let r = super::layout::centered(area, w, h);
    f.render_widget(Clear, r);
    let (ok, failed, freed) = job.counts();
    let total = job.items.len().max(1);
    let expected: u64 = job.items.iter().map(|i| i.frees).sum();
    let elapsed = job
        .finished
        .unwrap_or_else(Instant::now)
        .duration_since(job.started)
        .as_secs_f64();
    let (right, border) = if job.done() {
        (
            format!("finished in {elapsed:.1}s · Enter or Esc closes"),
            if failed > 0 { t().warn() } else { t().ok() },
        )
    } else {
        (format!("running {elapsed:.0}s"), t().border_focus())
    };
    let block = framed(&job.title, &right, r.width, border);
    let inner = block.inner(r);
    f.render_widget(block, r);
    if inner.height == 0 {
        return;
    }
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .split(inner);
    let label = format!(" {}/{} done ", ok + failed, total);
    let mut spans = vec![Span::styled(label.clone(), t().strong())];
    spans.extend(bar_spans(
        (ok + failed) as f64 / total as f64,
        usize::from(inner.width).saturating_sub(label.len() + 1),
        if failed > 0 { t().warn() } else { t().ok() },
    ));
    f.render_widget(Paragraph::new(Line::from(spans)), parts[0]);
    f.render_widget(
        Paragraph::new(Span::styled(
            format!(
                " {ok} done · {failed} failed · freed {} measured on disk (expected about {})",
                human(freed),
                human(expected as i64)
            ),
            t().text(),
        )),
        parts[1],
    );
    let cols = [
        col("", 3),
        col("expected", 11).r(),
        col("what", 20).flex(),
        col("result", 14).flex().p(2),
    ];
    let current = job
        .steps
        .iter()
        .position(|s| matches!(s, Step::Running | Step::Pending))
        .unwrap_or(job.steps.len().saturating_sub(1));
    render_list(
        f,
        app,
        parts[2],
        Block::new(),
        ListView {
            list: None,
            cols: &cols,
            n: job.items.len(),
            sel: current,
            empty: "",
        },
        |i| {
            let it = &job.items[i];
            let (mark, note, style) = match &job.steps[i] {
                Step::Pending => ("  ", String::new(), t().muted()),
                Step::Running => ("..", "running".into(), t().accent()),
                Step::Done(_) if job.quarantined.get(i).is_some_and(|q| q.is_some()) => (
                    "OK",
                    format!(
                        "quarantined {} (u in History restores)",
                        job.quarantined[i].clone().unwrap_or_default()
                    ),
                    t().ok(),
                ),
                Step::Done(b) => ("OK", format!("freed {}", human((*b).max(0))), t().ok()),
                Step::Failed(e) => ("!!", e.clone(), t().crit()),
            };
            (
                vec![
                    tx(mark),
                    tx(human(it.frees as i64)),
                    tx(it.what.clone()),
                    tx(note),
                ],
                style,
            )
        },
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

pub(crate) fn ctr_pick_key(c: &crate::docker::Container) -> String {
    format!("{}\t{}\t{}", c.runtime, c.id, c.name)
}

pub(crate) fn vol_pick_key(v: &crate::docker::Volume) -> String {
    format!("{}\t{}", v.runtime, v.name)
}

/// A volume no container uses (the only kind that may be removed).
pub(crate) fn volume_unused(r: &Report, i: usize) -> bool {
    r.volumes
        .get(i)
        .is_some_and(|v| v.links == 0 && r.users_of_volume(i).is_empty())
}

/// Can row `i` of a Docker page be picked, and its pick key.
pub(crate) fn docker_pick(r: &Report, sub: usize, i: usize) -> Option<String> {
    match sub {
        D_IMAGES => (!image_in_use(r, i)).then(|| image_pick_key(&r.images[i])),
        D_CONTAINERS => r
            .containers
            .get(i)
            .filter(|c| !c.running())
            .map(ctr_pick_key),
        D_VOLUMES => volume_unused(r, i).then(|| vol_pick_key(&r.volumes[i])),
        _ => None,
    }
}

/// Bytes a row of a Docker page frees when removed.
fn docker_frees(r: &Report, sub: usize, i: usize) -> u64 {
    match sub {
        D_IMAGES => r.images.get(i).map_or(0, |x| x.unique),
        D_CONTAINERS => r.containers.get(i).map_or(0, |c| c.writable + c.log_bytes),
        D_VOLUMES => r.volumes.get(i).map_or(0, |v| v.size),
        _ => 0,
    }
}

impl State {
    /// The picks of a Docker page.
    pub(crate) fn picks_of(&self, sub: usize) -> Option<&BTreeSet<String>> {
        match sub {
            D_IMAGES => Some(&self.img_picks),
            D_CONTAINERS => Some(&self.ctr_picks),
            D_VOLUMES => Some(&self.vol_picks),
            _ => None,
        }
    }

    fn picks_mut(&mut self, sub: usize) -> Option<&mut BTreeSet<String>> {
        match sub {
            D_IMAGES => Some(&mut self.img_picks),
            D_CONTAINERS => Some(&mut self.ctr_picks),
            D_VOLUMES => Some(&mut self.vol_picks),
            _ => None,
        }
    }

    /// Drop picks whose resource is gone or no longer pickable.
    pub(super) fn prune_picks(&mut self, r: Option<&Report>) {
        let Some(r) = r else { return };
        for sub in [D_IMAGES, D_CONTAINERS, D_VOLUMES] {
            let keys: BTreeSet<String> = (0..docker_rows(r, sub))
                .filter_map(|i| docker_pick(r, sub, i))
                .collect();
            if let Some(p) = self.picks_mut(sub) {
                p.retain(|k| keys.contains(k));
            }
        }
    }
}

/// How many rows of a Docker page are picked, and what they free.
pub(crate) fn docker_picked(r: &Report, sub: usize, st: &State) -> (usize, u64) {
    let Some(picks) = st.picks_of(sub) else {
        return (0, 0);
    };
    if picks.is_empty() {
        return (0, 0);
    }
    (0..docker_rows(r, sub))
        .filter(|&i| docker_pick(r, sub, i).is_some_and(|k| picks.contains(&k)))
        .fold((0, 0), |(n, b), i| (n + 1, b + docker_frees(r, sub, i)))
}

/// The remove actions for the picked rows of a Docker page.
pub(crate) fn docker_picked_items(r: &Report, sub: usize, st: &State) -> Vec<Item> {
    let Some(picks) = st.picks_of(sub) else {
        return Vec::new();
    };
    (0..docker_rows(r, sub))
        .filter(|&i| docker_pick(r, sub, i).is_some_and(|k| picks.contains(&k)))
        .filter_map(|i| docker_action(r, sub, i, KeyCode::Char('x')).ok().flatten())
        .flat_map(|(items, _)| items)
        .collect()
}

/// "Images · 3 picked · 1.2 GiB": a box title with its picks.
fn picked_title(base: &str, (n, b): (usize, u64)) -> String {
    if n == 0 {
        base.to_string()
    } else {
        format!("{base} · {n} picked · {}", human(b as i64))
    }
}

/// The pick mark of a row: "[x]", "[ ]", or " - " when it cannot be picked.
fn pick_mark(key: Option<String>, picks: &BTreeSet<String>) -> &'static str {
    match key {
        None => " - ",
        Some(k) if picks.contains(&k) => "[x]",
        Some(_) => "[ ]",
    }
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
    let kspan = |k: &str| Span::styled(format!(" {k} "), t().key());
    let line1 = Line::from(vec![
        Span::styled("Unused images ", t().muted()),
        Span::styled(
            format!("{} ({})", unused.len(), human(b_unused as i64)),
            t().warn().add_modifier(Modifier::BOLD),
        ),
        Span::styled("   Picked ", t().muted()),
        Span::styled(
            format!("{p_count} ({})", human(b_picked as i64)),
            t().ok().add_modifier(Modifier::BOLD),
        ),
        Span::styled("   in-use images are protected", t().muted()),
    ]);
    let line2 = Line::from(vec![
        kspan("u"),
        Span::raw(" remove ALL unused  "),
        kspan("Space"),
        Span::raw(" pick/unpick  "),
        kspan("a"),
        Span::raw(" pick all unused  "),
        kspan("c"),
        Span::raw(" clear  "),
        kspan("A"),
        Span::raw(" apply picked"),
    ]);
    f.render_widget(
        Paragraph::new(vec![line1, line2]).style(t().text()).block(
            framed(
                "Bulk image cleanup",
                "asks before removing",
                area.width,
                t().warn(),
            )
            .padding(Padding::horizontal(1)),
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

fn draw_docker_overview(f: &mut Frame, app: &App, r: &Report, area: Rect) {
    let running = r.containers.iter().filter(|c| c.running()).count();
    let unused_img: u64 = r.unused_images().map(|i| i.unique).sum();
    let unused_vol: u64 = r.unused_volumes().map(|v| v.size).sum();
    let stopped_w: u64 = r
        .containers
        .iter()
        .filter(|c| !c.running())
        .map(|c| c.writable)
        .sum();
    let total = docker_total(r);
    let logs = log_containers(r);
    let rows: Vec<(&str, u64, String)> = vec![
        (
            "Images",
            r.images_total(),
            format!(
                "{} images · {} unused, {} reclaimable",
                r.images.len(),
                r.unused_images().count(),
                human(unused_img as i64)
            ),
        ),
        (
            "Writable layers",
            r.writable_total(),
            format!(
                "{} running, {} stopped · stopped hold {}",
                running,
                r.containers.len() - running,
                human(stopped_w as i64)
            ),
        ),
        (
            "Container logs",
            r.logs_total(),
            format!(
                "{} containers log; biggest {}",
                logs.len(),
                logs.first()
                    .map(|&i| r.containers[i].name.clone())
                    .unwrap_or_else(|| "-".into())
            ),
        ),
        (
            "Volumes",
            r.volumes_total(),
            format!(
                "{} volumes · {} unused ({})",
                r.volumes.len(),
                r.unused_volumes().count(),
                human(unused_vol as i64)
            ),
        ),
        (
            "Build cache",
            r.build_cache,
            format!("{} reclaimable", human(r.build_cache_reclaimable as i64)),
        ),
    ];
    let parts = if app.cls.get() == Class::Wide {
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).split(area)
    } else {
        Layout::vertical([Constraint::Length(9), Constraint::Min(4)]).split(area)
    };
    let cols = [
        col("what", 16),
        col("size", 11).r(),
        col("share", 16).p(2),
        col("details", 16).flex().p(3),
    ];
    render_list(
        f,
        app,
        parts[0],
        panel(
            "Docker",
            &format!("{} · data root {}", human(total as i64), r.root_dir),
            parts[0].width,
            false,
        ),
        ListView {
            list: None,
            cols: &cols,
            n: rows.len(),
            sel: 0,
            empty: "",
        },
        |i| {
            let (k, b, note) = &rows[i];
            (
                vec![
                    tx(*k),
                    tx(human(*b as i64)),
                    Cx::Bar {
                        pct: pct_of(*b, total),
                        fill: *b as f64 / total.max(1) as f64,
                        style: t().accent(),
                    },
                    tx(note.clone()),
                ],
                t().text(),
            )
        },
    );
    let stacks = r.stacks();
    let cols = [
        col("stack", 16).flex(),
        col("running", 7).r(),
        col("uses", 11).r(),
        col("source folder", 16).flex().mid().p(2),
    ];
    render_list(
        f,
        app,
        parts[1],
        panel(
            "Biggest stacks",
            "→ Stacks for details",
            parts[1].width,
            false,
        ),
        ListView {
            list: None,
            cols: &cols,
            n: stacks.len().min(12),
            sel: 0,
            empty: "No compose stacks.",
        },
        |i| {
            let s = &stacks[i];
            (
                vec![
                    tx(s.name.clone()),
                    tx(format!("{}/{}", s.running, s.containers.len())),
                    tx(human(s.total() as i64)),
                    tx(s.working_dir.clone().unwrap_or_default()),
                ],
                t().text(),
            )
        },
    );
}

fn draw_docker_list(f: &mut Frame, app: &App, r: &Report, sub: usize, area: Rect) {
    let img_picks = &app.v.img_picks;
    let lv = |cols, n, empty| ListView {
        list: Some(List::Screen(DOCKER)),
        cols,
        n,
        sel: app.sel[DOCKER],
        empty,
    };
    let pn = |t: &str, right: String| panel(t, &right, area.width, true);
    match sub {
        D_STACKS => {
            let st = r.stacks();
            let cols = [
                col("stack", 16).flex(),
                col("running", 7).r(),
                col("total", 11).r(),
                col("images", 11).r().p(3),
                col("writable", 11).r().p(2),
                col("logs", 11).r().p(3),
                col("volumes", 11).r().p(2),
                col("source", 16).flex().mid().p(1),
            ];
            render_list(
                f,
                app,
                area,
                pn(
                    "Compose stacks",
                    format!("{} · Enter opens a stack", st.len()),
                ),
                lv(&cols, st.len(), "No compose stacks."),
                |i| {
                    let s = &st[i];
                    (
                        vec![
                            tx(s.name.clone()),
                            tx(format!("{}/{}", s.running, s.containers.len())),
                            tx(human(s.total() as i64)),
                            tx(human(s.image_bytes as i64)),
                            tx(human(s.writable as i64)),
                            tx(human(s.logs as i64)),
                            tx(human(s.volume_bytes as i64)),
                            tx(s.working_dir.clone().unwrap_or_else(|| "-".into())),
                        ],
                        t().text(),
                    )
                },
            );
        }
        D_CONTAINERS => {
            let cols = [
                col(super::PICK, 3),
                col("container", 18).flex(),
                col("state", 8).p(3),
                col("stack", 14).p(2),
                col("uses", 11).r(),
                col("writable", 11).r().p(3),
                col("log", 11).r().p(3),
                col("mounts", 6).r().p(1),
                col("image", 16).flex().p(1),
            ];
            render_list(
                f,
                app,
                area,
                pn(
                    &picked_title("Containers", docker_picked(r, D_CONTAINERS, &app.v)),
                    format!("{} · Space picks a stopped one", r.containers.len()),
                ),
                lv(&cols, r.containers.len(), "No containers."),
                |i| {
                    let c = &r.containers[i];
                    let mark = pick_mark(docker_pick(r, D_CONTAINERS, i), &app.v.ctr_picks);
                    (
                        vec![
                            tx(mark),
                            tx(if c.runtime == "podman" {
                                format!("{} [podman]", c.name)
                            } else {
                                c.name.clone()
                            }),
                            tx(c.state.clone()),
                            tx(stack_of(c)),
                            tx(human((c.writable + c.log_bytes) as i64)),
                            tx(human(c.writable as i64)),
                            tx(human(c.log_bytes as i64)),
                            tx(c.mounts.len().to_string()),
                            tx(c.image.clone()),
                        ],
                        if mark == "[x]" {
                            t().ok().add_modifier(Modifier::BOLD)
                        } else if c.running() {
                            t().ok()
                        } else {
                            t().warn()
                        },
                    )
                },
            );
        }
        D_IMAGES => {
            let image_users = r.image_users();
            let n_unused = unused_image_indices(r).len();
            let b_unused: u64 = unused_image_indices(r)
                .iter()
                .map(|&i| r.images[i].unique)
                .sum();
            let cols = [
                col(super::PICK, 3),
                col("group", 7).p(2),
                col("image", 20).flex(),
                col("size", 11).r().p(3),
                col("unique", 11).r(),
                col("shared", 11).r().p(1),
                col("status", 14).p(2),
                col("created", 13).p(1),
                col("used by", 12).flex().p(0),
            ];
            render_list(
                f,
                app,
                area,
                pn(
                    &picked_title("Images", docker_picked(r, D_IMAGES, &app.v)),
                    format!(
                        "{} · {n_unused} unused, {}",
                        r.images.len(),
                        human(b_unused as i64)
                    ),
                ),
                lv(&cols, r.images.len(), "No images."),
                |i| {
                    let im = &r.images[i];
                    let unused = !image_in_use(r, i);
                    let users: Vec<String> = image_users
                        .get(i)
                        .map(|u| u.iter().map(|&c| r.containers[c].name.clone()).collect())
                        .unwrap_or_default();
                    let status = if unused {
                        "UNUSED".to_string()
                    } else {
                        format!("{} container(s)", users.len().max(im.containers as usize))
                    };
                    let picked = unused && img_picks.contains(&image_pick_key(im));
                    let mark = if !unused {
                        " - "
                    } else if picked {
                        "[x]"
                    } else {
                        "[ ]"
                    };
                    let style = if picked {
                        t().ok().add_modifier(Modifier::BOLD)
                    } else if unused {
                        t().warn()
                    } else {
                        t().muted()
                    };
                    (
                        vec![
                            tx(mark),
                            tx(if unused { "UNUSED" } else { "IN USE" }),
                            tx(im.name.clone()),
                            tx(human(im.size as i64)),
                            tx(human(im.unique as i64)),
                            tx(human(im.shared as i64)),
                            tx(status),
                            tx(im.created.clone()),
                            tx(users.join(", ")),
                        ],
                        style,
                    )
                },
            );
        }
        D_VOLUMES => {
            let cols = [
                col(super::PICK, 3),
                col("status", 7),
                col("volume", 20).flex(),
                col("size", 11).r(),
                col("stack", 14).p(2),
                col("used by", 16).flex().p(1),
                col("on disk", 16).flex().mid().p(0),
            ];
            render_list(
                f,
                app,
                area,
                pn(
                    &picked_title("Volumes", docker_picked(r, D_VOLUMES, &app.v)),
                    format!(
                        "{}, {} · Space picks an unused one (RISKY)",
                        r.volumes.len(),
                        human(r.volumes_total() as i64)
                    ),
                ),
                lv(&cols, r.volumes.len(), "No volumes."),
                |i| {
                    let v = &r.volumes[i];
                    let users: Vec<String> = r
                        .users_of_volume(i)
                        .iter()
                        .map(|&c| r.containers[c].name.clone())
                        .collect();
                    let unused = v.links == 0 && users.is_empty();
                    let mark = pick_mark(docker_pick(r, D_VOLUMES, i), &app.v.vol_picks);
                    (
                        vec![
                            tx(mark),
                            tx(if unused { "UNUSED" } else { "IN USE" }),
                            tx(v.compose_name.clone().unwrap_or_else(|| v.name.clone())),
                            tx(human(v.size as i64)),
                            tx(v.project.clone().unwrap_or_else(|| "-".into())),
                            tx(if unused { "-".into() } else { users.join(", ") }),
                            tx(v.mountpoint.clone()),
                        ],
                        if mark == "[x]" {
                            t().ok().add_modifier(Modifier::BOLD)
                        } else if unused {
                            t().warn()
                        } else {
                            t().text()
                        },
                    )
                },
            );
        }
        D_LOGS => {
            let logs = log_containers(r);
            let cols = [
                col("size", 11).r(),
                col("container", 18).flex(),
                col("stack", 14).p(2),
                col("state", 8).p(1),
                col("log file", 16).flex().mid().p(0),
            ];
            render_list(
                f,
                app,
                area,
                pn(
                    "Container logs",
                    format!(
                        "{} · t truncates (keeps the last 10 MiB aside)",
                        human(r.logs_total() as i64)
                    ),
                ),
                lv(&cols, logs.len(), "No container logs."),
                |i| {
                    let c = &r.containers[logs[i]];
                    (
                        vec![
                            tx(human(c.log_bytes as i64)),
                            tx(c.name.clone()),
                            tx(stack_of(c)),
                            tx(c.state.clone()),
                            tx(c.log_path.clone()),
                        ],
                        t().text(),
                    )
                },
            );
        }
        _ => {
            let explain = |p: &str| -> &'static str {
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
            let cols = [
                col("size", 11).r(),
                col("folder", 20).flex().mid(),
                col("what it holds", 20).flex().p(1),
            ];
            render_list(
                f,
                app,
                area,
                pn(
                    "Storage on disk",
                    format!(
                        "build cache {} ({} reclaimable) · b prunes it",
                        human(r.build_cache as i64),
                        human(r.build_cache_reclaimable as i64)
                    ),
                ),
                lv(&cols, r.on_disk.len(), "Nothing measured on disk."),
                |i| {
                    let (p, b) = &r.on_disk[i];
                    (
                        vec![tx(human(*b as i64)), tx(p.clone()), tx(explain(p))],
                        t().text(),
                    )
                },
            );
        }
    }
}

fn draw_stack_page(f: &mut Frame, app: &App, r: &Report, s: &Stack, area: Rect) {
    // Images and volumes only when there is room for the services too.
    let bottom_h = if area.height >= 26 { 8 } else { 0 };
    let parts = Layout::vertical([
        Constraint::Length(6),
        Constraint::Min(4),
        Constraint::Length(bottom_h),
    ])
    .split(area);
    let info = vec![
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
    ];
    f.render_widget(
        Paragraph::new(info).wrap(Wrap { trim: false }).block(
            panel(
                &format!("Stack {}", s.name),
                "Esc back",
                parts[0].width,
                true,
            )
            .padding(Padding::horizontal(1)),
        ),
        parts[0],
    );
    let cols = [
        col("service", 14),
        col("container", 18).flex(),
        col("status", 18).p(2),
        col("writable", 11).r().p(3),
        col("log", 11).r().p(3),
        col("image", 16).flex().p(1),
        col("ports", 10).flex().p(0),
    ];
    render_list(
        f,
        app,
        parts[1],
        panel("Services", "", parts[1].width, false),
        ListView {
            list: None,
            cols: &cols,
            n: s.containers.len(),
            sel: 0,
            empty: "No containers.",
        },
        |k| {
            let c = &r.containers[s.containers[k]];
            (
                vec![
                    tx(c.service.clone().unwrap_or_else(|| c.name.clone())),
                    tx(c.name.clone()),
                    tx(c.status.clone()),
                    tx(human(c.writable as i64)),
                    tx(human(c.log_bytes as i64)),
                    tx(c.image.clone()),
                    tx(c.ports.clone()),
                ],
                t().text(),
            )
        },
    );
    if bottom_h == 0 {
        return;
    }
    let bottom = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(parts[2]);
    let cols = [col("unique", 11).r(), col("image", 10).flex()];
    render_list(
        f,
        app,
        bottom[0],
        panel("Images", "", bottom[0].width, false),
        ListView {
            list: None,
            cols: &cols,
            n: s.images.len(),
            sel: 0,
            empty: "",
        },
        |k| {
            let im = &r.images[s.images[k]];
            (
                vec![tx(human(im.unique as i64)), tx(im.name.clone())],
                t().text(),
            )
        },
    );
    let cols = [col("size", 11).r(), col("volume", 10).flex()];
    render_list(
        f,
        app,
        bottom[1],
        panel("Volumes", "", bottom[1].width, false),
        ListView {
            list: None,
            cols: &cols,
            n: s.volumes.len(),
            sel: 0,
            empty: "",
        },
        |k| {
            let v = &r.volumes[s.volumes[k]];
            (
                vec![
                    tx(human(v.size as i64)),
                    tx(v.compose_name.clone().unwrap_or_else(|| v.name.clone())),
                ],
                t().text(),
            )
        },
    );
}

fn heading(s: &str) -> Line<'static> {
    Line::styled(s.to_string(), t().strong())
}

fn draw_docker_detail(f: &mut Frame, app: &App, r: &Report, sub: usize, i: usize, area: Rect) {
    let mut lines: Vec<Line> = Vec::new();
    let title;
    match sub {
        D_STACKS => {
            if let Some(s) = r.stacks().get(i) {
                draw_stack_page(f, app, r, s, area);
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
            title = format!("Container {}", c.name);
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
            lines.push(heading("mounts"));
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
                    lines.push(Line::styled(format!("advice {advice}"), t().warn()));
                }
            }
            lines.push(Line::from(""));
            let rt = crate::docker::program(c.runtime);
            lines.push(Line::from(vec![
                Span::styled(format!("{:<11} ", "next"), t().muted()),
                Span::styled(
                    format!("{rt} logs --tail 50 {} · {rt} inspect {}", c.name, c.name),
                    t().accent(),
                ),
            ]));
        }
        D_IMAGES => {
            let Some(im) = r.images.get(i) else { return };
            title = format!("Image {}", im.name);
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
            lines.push(heading(&format!("used by {} container(s)", users.len())));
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
            lines.push(Line::styled(
                "Removing an unused image frees its unique size; docker pull brings it back.",
                t().muted(),
            ));
        }
        D_VOLUMES => {
            let Some(v) = r.volumes.get(i) else { return };
            title = format!(
                "Volume {}",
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
            lines.push(heading(&format!(
                "mounted by {} container(s) (docker counts {} links)",
                users.len(),
                v.links
            )));
            for c in users {
                let c = &r.containers[c];
                lines.push(Line::from(format!("  {}  {}", c.name, c.state)));
            }
            inside_lines("inside the volume", app.v.inside.get(&v.name), &mut lines);
            lines.push(Line::from(""));
            lines.push(Line::styled(
                "RISKY: a volume can hold a database or uploads; removing it cannot be undone.",
                t().crit(),
            ));
        }
        _ => return,
    }
    f.render_widget(
        Paragraph::new(lines)
            .style(t().text())
            .wrap(Wrap { trim: false })
            .block(panel(&title, "Esc back", area.width, true).padding(Padding::horizontal(1))),
        area,
    );
}

pub(super) fn draw_docker(f: &mut Frame, app: &App, area: Rect) {
    let Some(r) = &app.data.docker else {
        app.page.set(1);
        note_panel(
            f,
            area,
            "Docker",
            "Docker is not available on this host.".into(),
        );
        return;
    };
    let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).split(area);
    // The pages of Docker, switched with ← → or a click.
    let items: Vec<(String, bool)> = DSUB
        .iter()
        .enumerate()
        .map(|(i, s)| (s.to_string(), i == app.v.dsub && app.v.ddetail.is_none()))
        .collect();
    let lead = "  pages ← → ";
    let (mut spans, zones) = super::chips(&items, parts[0].x + widgets::width(lead) as u16, 0);
    spans.insert(0, Span::styled(lead, t().muted()));
    for (i, (x, w)) in zones.into_iter().enumerate() {
        if x + w <= parts[0].x + parts[0].width {
            app.hits
                .borrow_mut()
                .push((Rect::new(x, parts[0].y, w, 1), Hit::DSub(i)));
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), parts[0]);
    if let Some((sub, key)) = &app.v.ddetail {
        app.page.set(1);
        match docker_index(r, *sub, key) {
            Some(i) => draw_docker_detail(f, app, r, *sub, i, parts[1]),
            None => note_panel(
                f,
                parts[1],
                "Gone",
                format!("{key} is no longer there (it changed in the last scan). Esc to go back."),
            ),
        }
        return;
    }
    if app.v.dsub == D_OVERVIEW {
        app.page.set(1);
        draw_docker_overview(f, app, r, parts[1]);
    } else if app.v.dsub == D_IMAGES {
        let p = Layout::vertical([Constraint::Length(4), Constraint::Min(3)]).split(parts[1]);
        draw_image_action_bar(f, r, &app.v.img_picks, p[0]);
        draw_docker_list(f, app, r, app.v.dsub, p[1]);
    } else {
        draw_docker_list(f, app, r, app.v.dsub, parts[1]);
    }
}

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
    lines.push(heading(title));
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
        Some(Err(e)) => lines.push(Line::styled(format!("  not available: {e}"), t().muted())),
        None => lines.push(Line::styled("  (open the page again to load)", t().muted())),
    }
}

pub(super) fn docker_key(r: &Report, sub: usize, i: usize) -> Option<String> {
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
            if r.build_cache_old == 0 {
                return Err("no build cache unused for 7+ days".into());
            }
            Ok(Some((
                vec![docker_run(
                    "prune Docker build cache unused for 7 days".into(),
                    &["builder", "prune", "-f", "--filter", "until=168h"],
                    r.build_cache_old,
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

/// The action for a picked log: a rotated copy is removed, an active text
/// log truncated; None when neither may be done to it.
pub(crate) fn log_pick_item(l: &LogFile) -> Option<Item> {
    if l.rotated {
        log_remove_items(std::iter::once(l))
            .ok()
            .and_then(|mut v| v.pop())
    } else {
        log_truncate_item(l).ok()
    }
}

/// How many logs are picked and what acting on them frees.
pub(super) fn log_picked(app: &App) -> (usize, u64) {
    if app.v.log_picks.is_empty() {
        return (0, 0);
    }
    app.data
        .logs
        .iter()
        .filter(|l| app.v.log_picks.contains(&l.path))
        .filter_map(log_pick_item)
        .fold((0, 0), |(n, b), i| (n + 1, b + i.frees))
}

/// The actions for the picked logs: remove rotated, truncate active.
pub(super) fn log_picked_items(app: &App) -> Vec<Item> {
    app.data
        .logs
        .iter()
        .filter(|l| app.v.log_picks.contains(&l.path))
        .filter_map(log_pick_item)
        .collect()
}

/// The pick mark of a log group: all, some or none of what can be picked.
fn group_mark(app: &App, g: &LogGroup) -> &'static str {
    let can: Vec<&str> = g
        .files
        .iter()
        .map(|&i| &app.data.logs[i])
        .filter(|l| log_pick_item(l).is_some())
        .map(|l| l.path.as_str())
        .collect();
    let on = can.iter().filter(|p| app.v.log_picks.contains(**p)).count();
    match (can.len(), on) {
        (0, _) => " - ",
        (n, k) if k == n => "[x]",
        (_, 0) => "[ ]",
        _ => "[-]",
    }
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

pub(super) fn draw_logs(f: &mut Frame, app: &App, area: Rect) {
    let now = crate::util::now_secs();
    let groups = log_groups(app);
    let rows = log_rows(app, &groups);
    let (list, detail) = super::layout::split_detail(area, app.cls.get(), 12, 64);
    let total: u64 = app.data.logs.iter().map(|l| l.bytes).sum();
    let name_w = fit(
        rows.iter().map(|r| match r {
            LogRow::Group(gi) => groups[*gi].owner.chars().count() + 2,
            LogRow::File(_, li) => {
                let p = &app.data.logs[*li].path;
                p.rsplit('/').next().unwrap_or(p).chars().count() + 4
            }
        }),
        14,
        44,
    );
    let kind_w = fit(
        rows.iter().map(|r| match r {
            LogRow::Group(gi) => groups[*gi].category.chars().count(),
            LogRow::File(_, li) => app.data.logs[*li]
                .writer
                .as_deref()
                .map_or(0, |w| w.chars().count()),
        }),
        10,
        28,
    );
    let cols = [
        col(super::PICK, 3),
        col("log group / file", name_w),
        col("kind / writer", kind_w).p(2),
        col("size", 11).r(),
        col("files", 8).r().p(3),
        col("rotated", 18).r().p(1),
        col("changed", 7).r().p(2),
    ];
    render_list(
        f,
        app,
        list,
        panel(
            &picked_title("Logs", log_picked(app)),
            &format!(
                "{} in {} files · {} groups · journal {}",
                human(total as i64),
                app.data.logs.len(),
                groups.len(),
                app.data
                    .journal_bytes
                    .map(|j| human(j as i64))
                    .unwrap_or_else(|| "-".into())
            ),
            list.width,
            true,
        ),
        ListView {
            list: Some(List::Screen(LOGS)),
            cols: &cols,
            n: rows.len(),
            sel: app.sel[LOGS],
            empty: "No logs over 1 MiB were found.",
        },
        |k| match &rows[k] {
            LogRow::Group(gi) => {
                let g = &groups[*gi];
                let open = app.v.log_open.contains(&g.key);
                (
                    vec![
                        tx(group_mark(app, g)),
                        tx(format!("{} {}", if open { "▾" } else { "▸" }, g.owner)),
                        tx(g.category),
                        tx(human(g.total as i64)),
                        tx(if g.files.len() == 1 {
                            "1 file".to_string()
                        } else {
                            format!("{} files", g.files.len())
                        }),
                        tx(if g.rotated > 0 {
                            format!("{} rotated", human(g.rotated as i64))
                        } else {
                            String::new()
                        }),
                        tx(crate::insight::age_text(g.newest, now)),
                    ],
                    t().strong(),
                )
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
                let mark = match log_pick_item(l) {
                    None => " - ",
                    Some(_) if app.v.log_picks.contains(&l.path) => "[x]",
                    Some(_) => "[ ]",
                };
                (
                    vec![
                        tx(mark),
                        tx(format!(
                            "    {}",
                            l.path.rsplit('/').next().unwrap_or(&l.path)
                        )),
                        tx(l.writer.clone().unwrap_or_default()),
                        tx(human(l.bytes as i64)),
                        tx(state),
                        tx(rotation_mark(app, l)),
                        tx(crate::insight::age_text(l.mtime, now)),
                    ],
                    if mark == "[x]" {
                        t().ok().add_modifier(Modifier::BOLD)
                    } else if l.rotated {
                        t().muted()
                    } else {
                        t().text()
                    },
                )
            }
        },
    );
    let Some(detail) = detail else { return };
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
            lines.push(Line::styled(
                "Enter shows its files · Space picks them · x removes its rotated copies",
                t().muted(),
            ));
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
                    "security or accounting log: dux never touches it".to_string()
                } else if crate::cleanup::is_binary_log(std::path::Path::new(&l.path)) {
                    "binary journal: shrink with v (journalctl --vacuum-size)".to_string()
                } else if l.rotated {
                    "SAFE to remove (x)".to_string()
                } else {
                    "CAUTION: t truncates it in place and keeps the last 10 MiB aside".to_string()
                },
            ));
            if let Some(r) = rotation_detail(app, l) {
                lines.push(kv("rotation", r));
            }
            lines.push(heading("last lines"));
            for t_ in tail_lines(&l.path, 5) {
                lines.push(Line::styled(format!("  {t_}"), t().muted()));
            }
        }
        None => lines.push(Line::styled("No logs over 1 MiB were found.", t().muted())),
    }
    detail_panel(f, detail, "Details", lines);
}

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

/// The rotation marker of a log: "no rule", "rule broken", "no compress",
/// "no size limit" for an active log; "uncompressed" for a rotated copy
/// that `z` can compress.
pub(super) fn rotation_mark(app: &App, l: &LogFile) -> &'static str {
    let Some(r) = &app.data.rotation else {
        return "";
    };
    if l.rotated {
        if r.uncompressed
            .iter()
            .any(|c| c.path.as_os_str() == l.path.as_str())
        {
            "uncompressed"
        } else {
            ""
        }
    } else {
        r.marker(&l.path).unwrap_or("")
    }
}

/// The rotation line of a log's details.
fn rotation_detail(app: &App, l: &LogFile) -> Option<String> {
    let r = app.data.rotation.as_ref()?;
    if l.rotated {
        return r
            .uncompressed
            .iter()
            .find(|c| c.path.as_os_str() == l.path.as_str())
            .map(|c| {
                format!(
                    "uncompressed: z compresses it (about {} freed)",
                    human(c.frees() as i64)
                )
            });
    }
    let x = r.logs.iter().find(|x| x.path == l.path)?;
    let rule = x
        .rule
        .as_deref()
        .map_or("no logrotate rule".to_string(), |p| format!("rule {p}"));
    let issues: Vec<String> = x
        .issues
        .iter()
        .map(|i| match i {
            crate::logrotate::Issue::Broken(e) => format!("broken: {e}"),
            other => other.label().to_string(),
        })
        .collect();
    Some(if issues.is_empty() {
        rule
    } else {
        format!("{rule} · {} · Cleanup offers the fix", issues.join(" · "))
    })
}

/// `z`: compress the picked rotated logs, or those of the selected row.
fn log_compress(app: &App) -> Result<Option<(Vec<Item>, bool)>, String> {
    let paths: Vec<&str> = if app.v.log_picks.is_empty() {
        let groups = log_groups(app);
        let rows = log_rows(app, &groups);
        let files: Vec<usize> = match rows.get(app.sel[LOGS]) {
            Some(LogRow::Group(gi)) => groups[*gi].files.clone(),
            Some(LogRow::File(_, li)) => vec![*li],
            None => Vec::new(),
        };
        files
            .iter()
            .map(|&i| app.data.logs[i].path.as_str())
            .collect()
    } else {
        app.data
            .logs
            .iter()
            .filter(|l| app.v.log_picks.contains(&l.path))
            .map(|l| l.path.as_str())
            .collect()
    };
    let now = crate::util::now_secs();
    let mut items = Vec::new();
    let mut why = None;
    for p in paths {
        let rotated = app.data.logs.iter().any(|l| l.path == p && l.rotated);
        if !rotated {
            continue;
        }
        match crate::compress::item_for_path(p, now) {
            Ok(i) => items.push(i),
            Err(e) => why = why.or(Some(e)),
        }
    }
    if items.is_empty() {
        return Err(why.unwrap_or_else(|| {
            "No uncompressed rotated log here; Cleanup lists every one that can be compressed."
                .into()
        }));
    }
    Ok(Some((items, false)))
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
        KeyCode::Char('x') => {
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
/// (kept for the web dashboard's `location` field).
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
    /// A folder holding two or more projects (never a project itself).
    Folder(String, Vec<usize>),
    /// A project; `true` when listed inside an open folder row.
    Project(usize, bool),
    /// Items under 1 MiB, folded into one row: (key, count, bytes).
    Small(String, usize, u64),
}

/// Projects and folders smaller than this sit behind a "+N small" row.
pub(crate) const SMALL: u64 = 1 << 20;

/// Projects by the folder they are listed under (insight::project_groups).
fn proj_folders(app: &App) -> BTreeMap<String, Vec<usize>> {
    let mut m: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, g) in crate::insight::project_groups(&app.data.projects)
        .into_iter()
        .enumerate()
    {
        m.entry(g).or_default().push(i);
    }
    m
}

fn proj_rows(app: &App) -> Vec<ProjRow> {
    let ps = &app.data.projects;
    let total = |v: &[usize]| v.iter().map(|&i| ps[i].total).sum::<u64>();
    // A folder with one project shows just the project.
    let mut top: Vec<(Option<String>, Vec<usize>)> = proj_folders(app)
        .into_iter()
        .map(|(k, v)| {
            if v.len() >= 2 {
                (Some(k), v)
            } else {
                (None, v)
            }
        })
        .collect();
    top.sort_by_key(|(_, v)| std::cmp::Reverse(total(v)));
    for (_, v) in top.iter_mut() {
        v.sort_by_key(|&i| std::cmp::Reverse(ps[i].total));
    }
    let mut out = Vec::new();
    let (big, small): (Vec<_>, Vec<_>) = top.into_iter().partition(|(_, v)| total(v) >= SMALL);
    let show_small = app.v.small_open.contains("projects");
    for (k, v) in big
        .into_iter()
        .chain(small.iter().filter(|_| show_small).cloned())
    {
        let Some(k) = k else {
            out.push(ProjRow::Project(v[0], false));
            continue;
        };
        if app.v.proj_open.contains(&k) {
            let (b, s): (Vec<usize>, Vec<usize>) = v.iter().partition(|&&i| ps[i].total >= SMALL);
            out.push(ProjRow::Folder(k.clone(), v));
            out.extend(b.into_iter().map(|i| ProjRow::Project(i, true)));
            let key = format!("in:{k}");
            if !s.is_empty() {
                if app.v.small_open.contains(&key) {
                    out.extend(s.into_iter().map(|i| ProjRow::Project(i, true)));
                } else {
                    let bytes = s.iter().map(|&i| ps[i].total).sum();
                    out.push(ProjRow::Small(key, s.len(), bytes));
                }
            }
        } else {
            out.push(ProjRow::Folder(k, v));
        }
    }
    if !small.is_empty() && !show_small {
        let n = small.iter().map(|(_, v)| v.len()).sum();
        let bytes = small.iter().map(|(_, v)| total(v)).sum();
        out.push(ProjRow::Small("projects".into(), n, bytes));
    }
    out
}

/// The projects a row stands for: one, or every project in a folder.
fn proj_row_members(r: &ProjRow) -> Vec<usize> {
    match r {
        ProjRow::Folder(_, v) => v.clone(),
        ProjRow::Project(i, _) => vec![*i],
        ProjRow::Small(..) => Vec::new(),
    }
}

/// "[x]" all picked, "[-]" some, "[ ]" none.
fn pick_box(app: &App, members: &[usize]) -> &'static str {
    let n = members
        .iter()
        .filter(|&&i| app.v.proj_picks.contains(&app.data.projects[i].path))
        .count();
    if n == 0 {
        "[ ]"
    } else if n == members.len() {
        "[x]"
    } else {
        "[-]"
    }
}

/// Space on a row: pick its project(s), or unpick when all are picked.
fn proj_toggle(app: &mut App, members: &[usize]) {
    let paths: Vec<String> = members
        .iter()
        .map(|&i| app.data.projects[i].path.clone())
        .collect();
    if paths.iter().all(|p| app.v.proj_picks.contains(p)) {
        for p in &paths {
            app.v.proj_picks.remove(p);
        }
    } else {
        app.v.proj_picks.extend(paths);
    }
}

/// The build output of every picked project, as remove actions: the same
/// items the project page builds, never a never-touch folder.
pub(super) fn picked_project_items(app: &App) -> Vec<Item> {
    app.data
        .projects
        .iter()
        .filter(|p| app.v.proj_picks.contains(&p.path))
        .flat_map(|p| p.artifact_dirs.iter())
        .filter(|(d, _)| !crate::protect::covered(&app.protected, d))
        .map(|(d, b)| Item {
            level: 4,
            what: format!("remove {d}"),
            action: Action::RemoveTree { path: d.into() },
            frees: *b,
            provenance: crate::cleanup::Provenance::Unprovenanced,
        })
        .collect()
}

/// Picked projects and the build output they hold.
fn picked_summary(app: &App) -> (usize, u64) {
    app.data
        .projects
        .iter()
        .filter(|p| app.v.proj_picks.contains(&p.path))
        .fold((0, 0), |(n, b), p| (n + 1, b + p.artifacts))
}

/// A project's parts, "ui (node) · backend (go)", relative to its root.
pub(crate) fn components_text(p: &Project, max: usize) -> String {
    let mut v: Vec<String> = p
        .components
        .iter()
        .take(max)
        .map(|c| {
            format!(
                "{} ({})",
                c.path
                    .strip_prefix(&p.path)
                    .unwrap_or(&c.path)
                    .trim_start_matches('/'),
                c.kinds.join(", ")
            )
        })
        .collect();
    if p.components.len() > max {
        v.push(format!("+{} more", p.components.len() - max));
    }
    if v.is_empty() {
        "-".into()
    } else {
        v.join(" · ")
    }
}

/// A column as wide as its widest cell, between `min` and `max`.
/// A column as wide as its widest cell, between `min` and `max`.
pub(crate) fn fit(cells: impl Iterator<Item = usize>, min: u16, max: u16) -> u16 {
    (cells.max().unwrap_or(0).min(usize::from(u16::MAX)) as u16).clamp(min, max)
}

/// The cells of a "+N small" row: "+ 3 small projects", "under 1 MiB", size.
pub(crate) fn small_cells(n: usize, bytes: u64, what: &str) -> Vec<Cx> {
    vec![
        tx(format!("  + {n} small {what}")),
        tx("each under 1 MiB"),
        tx(human(bytes as i64)),
    ]
}

/// A project's name, with its folder when another project has the same
/// name (seven worktrees of one repo all read "dux" otherwise).
pub(super) fn proj_label(app: &App, i: usize) -> String {
    let p = &app.data.projects[i];
    let folder = p.path.rsplit('/').next().unwrap_or(&p.path);
    if p.name.is_empty() {
        return folder.to_string();
    }
    let same = app
        .data
        .projects
        .iter()
        .filter(|q| q.name == p.name)
        .count();
    if same > 1 && folder != p.name {
        format!("{} · {folder}", p.name)
    } else {
        p.name.clone()
    }
}

pub(super) fn draw_projects(f: &mut Frame, app: &App, area: Rect) {
    let now = crate::util::now_secs();
    let rows = proj_rows(app);
    let folders = proj_folders(app);
    let (list, detail) = super::layout::split_detail(area, app.cls.get(), 8, 60);
    let reclaim: u64 = app.data.projects.iter().map(|p| p.artifacts).sum();
    let shown = || {
        rows.iter().filter_map(|r| match r {
            ProjRow::Project(i, _) => Some(&app.data.projects[*i]),
            _ => None,
        })
    };
    let cols = [
        col(
            "project",
            fit(
                rows.iter().map(|r| match r {
                    ProjRow::Folder(k, _) => k.chars().count() + 13,
                    ProjRow::Project(i, inside) => {
                        proj_label(app, *i).chars().count() + if *inside { 8 } else { 6 }
                    }
                    ProjRow::Small(..) => 20,
                }),
                12,
                48,
            ),
        ),
        col(
            "type",
            fit(shown().map(|p| p.type_label().chars().count()), 12, 30),
        )
        .p(2),
        col("total", 11).r(),
        col("build/cache", 11).r().p(3),
        col("git", 11).r().p(1),
        col("idle", 6).r().p(2),
        col("path", 16).flex().mid().p(0),
    ];
    let (picked, picked_bytes) = picked_summary(app);
    let mut sub = format!(
        "{} in {} folders · {} rebuildable",
        app.data.projects.len(),
        folders.len(),
        human(reclaim as i64)
    );
    if picked > 0 {
        sub.push_str(&format!(
            " · {picked} picked ({}) · A cleans",
            human(picked_bytes as i64)
        ));
    }
    render_list(
        f,
        app,
        list,
        panel("Projects", &sub, list.width, true),
        ListView {
            list: Some(List::Screen(PROJECTS)),
            cols: &cols,
            n: rows.len(),
            sel: app.sel[PROJECTS],
            empty: "No projects found.",
        },
        |k| match &rows[k] {
            ProjRow::Folder(key, v) => {
                let ps = || v.iter().map(|&i| &app.data.projects[i]);
                (
                    vec![
                        tx(format!(
                            "{} {} folder {key}",
                            pick_box(app, v),
                            if app.v.proj_open.contains(key) {
                                "▾"
                            } else {
                                "▸"
                            }
                        )),
                        tx(format!("{} projects", v.len())),
                        tx(human(ps().map(|p| p.total).sum::<u64>() as i64)),
                        tx(human(ps().map(|p| p.artifacts).sum::<u64>() as i64)),
                        tx(human(ps().map(|p| p.git).sum::<u64>() as i64)),
                        tx(""),
                        tx(""),
                    ],
                    t().strong(),
                )
            }
            ProjRow::Project(i, inside) => {
                let p = &app.data.projects[*i];
                let idle = (now - p.last_activity).max(0) / 86_400;
                let b = pick_box(app, &[*i]);
                (
                    vec![
                        tx(if *inside {
                            format!("    {b} {}", proj_label(app, *i))
                        } else {
                            format!("{b}   {}", proj_label(app, *i))
                        }),
                        tx(p.type_label()),
                        tx(human(p.total as i64)),
                        tx(human(p.artifacts as i64)),
                        tx(human(p.git as i64)),
                        tx(format!("{idle}d")),
                        // Inside a folder row the folder is shown there.
                        tx(
                            match folders
                                .iter()
                                .find(|(_, v)| v.contains(i))
                                .and_then(|(k, _)| p.path.strip_prefix(k.as_str()))
                            {
                                Some(r) if *inside && !r.is_empty() => format!("…{r}"),
                                _ => p.path.clone(),
                            },
                        ),
                    ],
                    if p.artifacts > 100 << 20 && idle > 30 {
                        t().warn()
                    } else {
                        t().text()
                    },
                )
            }
            ProjRow::Small(_, n, b) => (small_cells(*n, *b, "projects"), t().muted()),
        },
    );
    let Some(detail) = detail else { return };
    let lines: Vec<Line> = match rows.get(app.sel[PROJECTS]) {
        Some(ProjRow::Project(i, _)) => {
            let p = &app.data.projects[*i];
            let mut v = vec![
                kv("project", format!("{} · {}", p.name, p.type_label())),
                kv("path", p.path.clone()),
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
                kv("parts", components_text(p, 8)),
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
        Some(ProjRow::Folder(k, v)) => vec![
            kv("folder", k.clone()),
            kv(
                "holds",
                format!(
                    "{} projects · build output {}",
                    v.len(),
                    human(
                        v.iter()
                            .map(|&i| app.data.projects[i].artifacts)
                            .sum::<u64>() as i64
                    )
                ),
            ),
            kv(
                "projects",
                v.iter()
                    .take(12)
                    .map(|&i| app.data.projects[i].name.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Line::styled(
                "A folder, not a project. Enter opens it; Space picks every project in it.",
                t().muted(),
            ),
        ],
        Some(ProjRow::Small(..)) => vec![Line::from(
            "Folders and projects under 1 MiB are folded into this row. Enter shows them.",
        )],
        None => vec![Line::styled("No projects found.", t().muted())],
    };
    detail_panel(f, detail, "Details", lines);
}

// ------------------------------------------------------------- overview ----

/// One group on the Overview: its screen, name, size, what is biggest in
/// it (name, bytes; biggest first) and a one-line note.
pub(super) struct GroupRow {
    pub screen: usize,
    pub name: &'static str,
    pub bytes: u64,
    pub top: Vec<(String, u64)>,
    pub note: String,
}

fn docker_total(r: &Report) -> u64 {
    r.images_total() + r.writable_total() + r.logs_total() + r.volumes_total() + r.build_cache
}

fn top3(mut v: Vec<(String, u64)>) -> Vec<(String, u64)> {
    v.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
    v.truncate(3);
    v
}

/// The groups of view 4 with their sizes, biggest first.
pub(super) fn overview_rows(app: &App) -> Vec<GroupRow> {
    let mut v = Vec::new();
    match &app.data.docker {
        Some(r) => {
            let unused: u64 = r.unused_volumes().map(|x| x.size).sum();
            v.push(GroupRow {
                screen: DOCKER,
                name: "Docker",
                bytes: docker_total(r),
                top: top3(vec![
                    ("images".into(), r.images_total()),
                    ("volumes".into(), r.volumes_total()),
                    ("writable layers".into(), r.writable_total()),
                    ("container logs".into(), r.logs_total()),
                    ("build cache".into(), r.build_cache),
                ]),
                note: format!(
                    "{} containers · {} unused in volumes",
                    r.containers.len(),
                    human(unused as i64)
                ),
            });
        }
        None => v.push(GroupRow {
            screen: DOCKER,
            name: "Docker",
            bytes: 0,
            top: Vec::new(),
            note: "Docker or Podman not found".into(),
        }),
    }
    let folders = proj_folders(app).len();
    let build: u64 = app.data.projects.iter().map(|p| p.artifacts).sum();
    v.push(GroupRow {
        screen: PROJECTS,
        name: "Projects",
        bytes: app.data.projects.iter().map(|p| p.total).sum(),
        note: format!(
            "{} projects in {} folders · {} rebuildable",
            app.data.projects.len(),
            folders,
            human(build as i64)
        ),
        // The biggest projects themselves, never the folders they sit in.
        top: top3(
            app.data
                .projects
                .iter()
                .map(|p| (p.name_or_dir(), p.total))
                .collect(),
        ),
    });
    v.push(GroupRow {
        screen: SERVICES,
        name: "Services",
        bytes: app.data.services.iter().map(|s| s.total).sum(),
        top: top3(
            app.data
                .services
                .iter()
                .map(|s| (s.name.clone(), s.total))
                .collect(),
        ),
        note: format!("{} running services", app.data.services.len()),
    });
    let groups = log_groups(app);
    v.push(GroupRow {
        screen: LOGS,
        name: "Logs",
        bytes: app.data.logs.iter().map(|l| l.bytes).sum(),
        top: top3(groups.iter().map(|g| (g.owner.clone(), g.total)).collect()),
        note: format!(
            "{} files · journal {}",
            app.data.logs.len(),
            app.data
                .journal_bytes
                .map(|j| human(j as i64))
                .unwrap_or_else(|| "-".into())
        ),
    });
    v.push(super::dupes::overview_row(app));
    v.sort_by_key(|g| std::cmp::Reverse(g.bytes));
    v
}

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

/// The letter that opens a group.
fn group_key(screen: usize) -> char {
    match screen {
        DOCKER => 'd',
        PROJECTS => 'p',
        SERVICES => 's',
        DUPES => 'f',
        _ => 'l',
    }
}

/// Usage by group (spec UI-7): one card per group with its size, its share
/// of the disk used and its three biggest parts; 3 cards a row when wide,
/// 2 when medium, 1 when narrow (2 when there is no height for 1).
pub(super) fn draw_overview(f: &mut Frame, app: &App, area: Rect) {
    let rows = overview_rows(app);
    app.page.set(rows.len().max(1));
    let used = app
        .data
        .disks
        .iter()
        .find(|d| d.path == app.root)
        .map(|d| d.usage.used)
        .unwrap_or(0);
    let both = docker_in_services(app);
    let mut note = vec![Line::from(
        "Groups overlap, so they do not add up to the disk: a project's logs are also under Logs, a service's data folders may hold Docker's data.",
    )];
    if both > 0 {
        note.push(Line::from(format!(
            "{} of the Services total is Docker's and containerd's data, which Docker counts too.",
            human(both as i64)
        )));
    }
    note.push(Line::styled(
        "Everything else on the disk: 1 Disk usage and 2 Disk map. What can be cleaned: 5 Cleanup.",
        t().muted(),
    ));
    // The note box is as tall as its wrapped text.
    let text_w = usize::from(area.width.saturating_sub(4)).max(1);
    let note_h = note
        .iter()
        .map(|l| l.width().div_ceil(text_w).max(1))
        .sum::<usize>() as u16
        + 2;
    let mut ncol: usize = match app.cls.get() {
        Class::Wide => 3,
        Class::Medium => 2,
        Class::Narrow => 1,
    };
    if ncol == 1 && usize::from(area.height) < rows.len() * 4 {
        ncol = 2;
    }
    let nrow = rows.len().div_ceil(ncol).max(1) as u16;
    let show_note = area.height >= nrow * 4 + note_h;
    let cards_h = area.height - if show_note { note_h } else { 0 };
    let card_h = (cards_h / nrow).clamp(3, 7);
    let sel = app.sel[OVERVIEW].min(rows.len().saturating_sub(1));
    for (r, chunk) in rows.chunks(ncol).enumerate() {
        let y = area.y + r as u16 * card_h;
        if y + card_h > area.y + area.height {
            break;
        }
        let line = Rect::new(area.x, y, area.width, card_h);
        let cells = Layout::horizontal(vec![Constraint::Ratio(1, ncol as u32); ncol]).split(line);
        for (c, g) in chunk.iter().enumerate() {
            let i = r * ncol + c;
            draw_card(f, cells[c], g, used, i == sel);
            app.hits.borrow_mut().push((cells[c], Hit::Card(i)));
        }
    }
    if show_note {
        let y = area.y + nrow * card_h;
        let r = Rect::new(area.x, y, area.width, note_h.min(area.y + area.height - y));
        detail_panel(f, r, "About these numbers", note);
    }
}

fn draw_card(f: &mut Frame, area: Rect, g: &GroupRow, used: u64, focus: bool) {
    let title = format!("{} {}", group_key(g.screen), g.name);
    let block = panel(&title, &human(g.bytes as i64), area.width, focus);
    let block = if focus {
        block.title_style(t().selected())
    } else {
        block
    };
    let inner = block.inner(area).inner(ratatui::layout::Margin::new(1, 0));
    f.render_widget(block, area);
    if inner.height == 0 || inner.width < 4 {
        return;
    }
    let w = usize::from(inner.width);
    let mut lines = Vec::new();
    let pct = if used > 0 { pct_of(g.bytes, used) } else { 0.0 };
    let label = format!("{pct:>5.1}% of used ");
    let mut spans = vec![Span::styled(label.clone(), t().strong())];
    spans.extend(bar_spans(
        pct / 100.0,
        w.saturating_sub(label.len()),
        t().accent(),
    ));
    lines.push(Line::from(spans));
    let room = usize::from(inner.height).saturating_sub(1);
    let items = room.min(3).min(g.top.len().max(1));
    if g.top.is_empty() && room > 0 {
        lines.push(Line::styled(widgets::trunc_end(&g.note, w), t().muted()));
    } else {
        for (name, b) in g.top.iter().take(items) {
            let size = human(*b as i64);
            let nw = w.saturating_sub(size.len() + 1);
            lines.push(Line::from(vec![
                Span::styled(widgets::pad(&widgets::printable(name), nw), t().text()),
                Span::raw(" "),
                Span::styled(size, t().text()),
            ]));
        }
        if room > items && !g.note.is_empty() {
            lines.push(Line::styled(widgets::trunc_end(&g.note, w), t().muted()));
        }
    }
    f.render_widget(Paragraph::new(lines), inner);
}

// -------------------------------------------------------------- history ----

pub(crate) struct HistoryRow {
    pub t: i64,
    pub ok: Option<bool>,
    pub what: String,
    pub bytes: i64,
    pub note: String,
    /// The quarantine entry the action was moved to (dux undo).
    pub qid: Option<String>,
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
                    qid: None,
                }
            } else {
                HistoryRow {
                    t: x["t"].as_i64().unwrap_or(0),
                    ok: x["ok"].as_bool(),
                    what: x["what"].as_str().unwrap_or("").to_string(),
                    bytes: x["frees"].as_i64().unwrap_or(0),
                    note: x["error"].as_str().unwrap_or("").to_string(),
                    // A delete moved to quarantine (not a restore or purge).
                    qid: x["quarantine"]
                        .as_str()
                        .filter(|_| {
                            x["phase"] == "result"
                                && !matches!(x["action"].as_str(), Some("restore" | "purge"))
                        })
                        .map(String::from),
                }
            }
        })
        .collect();
    v.reverse();
    v
}

/// A History row's note: in quarantine (u restores), or what was recorded.
fn history_note(app: &App, h: &HistoryRow) -> String {
    match &h.qid {
        Some(id) if app.v.q_ids.contains(id) => {
            format!("in quarantine {id} · u restores")
        }
        Some(id) => format!("was in quarantine {id} (restored or purged)"),
        None => h.note.clone(),
    }
}

pub(super) fn draw_history(f: &mut Frame, app: &mut App, area: Rect) {
    if app.v.history_at.is_none_or(|t| t.elapsed().as_secs() >= 5) {
        app.v.history = load_history();
        app.v.q_ids = crate::quarantine::list()
            .into_iter()
            .map(|e| e.id)
            .collect();
        app.v.history_at = Some(Instant::now());
        app.clamp_sel(HISTORY);
    }
    let app = &*app;
    let now = crate::util::now_secs();
    let freed: i64 = app
        .v
        .history
        .iter()
        .filter(|h| h.ok.is_none())
        .map(|h| h.bytes)
        .sum();
    let (list, detail) = super::layout::split_detail(area, app.cls.get(), 6, 60);
    let cols = [
        col("when", 9).r(),
        col("result", 7),
        col("freed", 18).r().p(2),
        col("action", 20).flex(),
        col("note", 12).flex().p(1),
    ];
    render_list(
        f,
        app,
        list,
        panel(
            "History",
            &format!(
                "batches freed {} measured · {}",
                human(freed),
                crate::cleanup::AUDIT_LOG
            ),
            list.width,
            true,
        ),
        ListView {
            list: Some(List::Screen(HISTORY)),
            cols: &cols,
            n: app.v.history.len(),
            sel: app.sel[HISTORY],
            empty: "dux has not changed anything on this host yet.",
        },
        |i| {
            let h = &app.v.history[i];
            let (mark, style) = match h.ok {
                Some(true) => ("done", t().ok()),
                Some(false) => ("FAILED", t().crit()),
                None => ("batch", t().accent()),
            };
            (
                vec![
                    tx(format!("{} ago", crate::insight::age_text(h.t, now))),
                    tx(mark),
                    // A step records what it was expected to free; a batch
                    // line records what was measured on disk.
                    tx(if h.ok.is_none() {
                        format!("{} measured", human(h.bytes))
                    } else {
                        format!("~{} expected", human(h.bytes))
                    }),
                    tx(h.what.clone()),
                    tx(history_note(app, h)),
                ],
                style,
            )
        },
    );
    if let Some(d) = detail {
        let lines = match app.v.history.get(app.sel[HISTORY]) {
            Some(h) => vec![
                kv(
                    "when",
                    format!("{} ago", crate::insight::age_text(h.t, now)),
                ),
                kv("action", h.what.clone()),
                kv(
                    "result",
                    match h.ok {
                        Some(true) => "done".to_string(),
                        Some(false) => "FAILED".to_string(),
                        None => "batch total".to_string(),
                    },
                ),
                kv("freed", human(h.bytes)),
                kv("note", history_note(app, h)),
            ],
            None => vec![Line::styled("Nothing recorded yet.", t().muted())],
        };
        detail_panel(f, d, "Entry", lines);
    }
}

// ----------------------------------------------------------------- keys ----

pub(super) fn rows(app: &App, screen: usize) -> usize {
    match screen {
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

/// Switch the Docker page, remembering where the cursor was on each.
pub(super) fn set_dsub(app: &mut App, sub: usize) {
    app.v.dsel[app.v.dsub] = app.sel[DOCKER];
    app.v.dsub = sub % DSUB.len();
    app.sel[DOCKER] = app.v.dsel[app.v.dsub];
    app.clamp_sel(DOCKER);
}

/// Keep the remembered Docker cursors on rows that exist after new data.
pub(super) fn clamp(app: &mut App) {
    if let Some(r) = &app.data.docker {
        for (sub, sel) in app.v.dsel.iter_mut().enumerate() {
            *sel = (*sel).min(docker_rows(r, sub).saturating_sub(1));
        }
    }
}

/// Open a confirmation for these items (RISKY ones need D).
pub(super) fn confirm(app: &mut App, items: Vec<Item>, force_risky: bool) {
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
    // A scan running in the background blocks nothing: every action
    // checks its target again when it runs (SAFE-5).
    match app.tab {
        DOCKER => {
            let Some(r) = app.data.docker.clone() else {
                return false;
            };
            // A detail page handles its own keys only: q, digits, Tab, ?
            // and the group letters work there as everywhere.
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
                    KeyCode::Right | KeyCode::Enter | KeyCode::Char(' ') => {}
                    _ => return false,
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
                        // Cleared when the confirmation is accepted, like
                        // the other Docker picks; Esc keeps them.
                        confirm(app, items, false);
                    }
                    true
                }
                KeyCode::Char(' ') if matches!(app.v.dsub, D_CONTAINERS | D_VOLUMES) => {
                    let sub = app.v.dsub;
                    let n = docker_rows(&r, sub);
                    if n > 0 {
                        let i = app.sel[DOCKER].min(n - 1);
                        match docker_pick(&r, sub, i) {
                            None => {
                                app.message = if sub == D_CONTAINERS {
                                    "This container is running; only stopped ones can be picked."
                                        .into()
                                } else {
                                    "This volume is used by a container; only unused ones can be picked."
                                        .into()
                                }
                            }
                            Some(k) => {
                                if let Some(p) = app.v.picks_mut(sub) {
                                    if !p.remove(&k) {
                                        p.insert(k);
                                    }
                                }
                                app.sel[DOCKER] = (i + 1).min(n - 1);
                            }
                        }
                    }
                    true
                }
                KeyCode::Char('a') if matches!(app.v.dsub, D_CONTAINERS | D_VOLUMES) => {
                    let sub = app.v.dsub;
                    let keys: Vec<String> = (0..docker_rows(&r, sub))
                        .filter_map(|i| docker_pick(&r, sub, i))
                        .collect();
                    if let Some(p) = app.v.picks_mut(sub) {
                        p.extend(keys.iter().cloned());
                    }
                    app.message = format!(
                        "Picked {} {} · A removes them (asks first), c clears.",
                        keys.len(),
                        if sub == D_CONTAINERS {
                            "stopped containers"
                        } else {
                            "unused volumes"
                        }
                    );
                    true
                }
                KeyCode::Char('c') if matches!(app.v.dsub, D_CONTAINERS | D_VOLUMES) => {
                    if let Some(p) = app.v.picks_mut(app.v.dsub) {
                        p.clear();
                    }
                    app.message = "Picks cleared.".into();
                    true
                }
                KeyCode::Char('A') if matches!(app.v.dsub, D_CONTAINERS | D_VOLUMES) => {
                    let sub = app.v.dsub;
                    let items = docker_picked_items(&r, sub, &app.v);
                    if items.is_empty() {
                        app.message = "Nothing picked: Space picks a row, a picks all.".into();
                    } else {
                        // Containers may hold the only copy of data; volumes do.
                        // The picks are cleared when the confirmation is accepted.
                        confirm(app, items, true);
                    }
                    true
                }
                KeyCode::Right | KeyCode::Left => {
                    let n = DSUB.len();
                    let to = if code == KeyCode::Right {
                        app.v.dsub + 1
                    } else {
                        app.v.dsub + n - 1
                    };
                    set_dsub(app, to);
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
            KeyCode::Char(' ') => {
                let groups = log_groups(app);
                let rows = log_rows(app, &groups);
                let files: Vec<usize> = match rows.get(app.sel[LOGS]) {
                    Some(LogRow::Group(gi)) => groups[*gi].files.clone(),
                    Some(LogRow::File(_, li)) => vec![*li],
                    None => Vec::new(),
                };
                let paths: Vec<String> = files
                    .iter()
                    .map(|&i| &app.data.logs[i])
                    .filter(|l| log_pick_item(l).is_some())
                    .map(|l| l.path.clone())
                    .collect();
                if paths.is_empty() {
                    app.message = if files.is_empty() {
                        String::new()
                    } else {
                        "Nothing here can be picked: protected, binary, or a rotated copy still open."
                            .into()
                    };
                } else {
                    let all_on = paths.iter().all(|p| app.v.log_picks.contains(p));
                    for p in paths {
                        if all_on {
                            app.v.log_picks.remove(&p);
                        } else {
                            app.v.log_picks.insert(p);
                        }
                    }
                    app.sel[LOGS] = (app.sel[LOGS] + 1).min(rows.len().saturating_sub(1));
                }
                true
            }
            KeyCode::Char(c @ ('a' | 'r')) => {
                // a: everything that can be picked on the rows shown (a
                // folded group stands for its files); r: every rotated copy.
                let paths: Vec<String> = app
                    .data
                    .logs
                    .iter()
                    .filter(|l| c == 'a' || l.rotated)
                    .filter(|l| log_pick_item(l).is_some())
                    .map(|l| l.path.clone())
                    .collect();
                let n = paths.len();
                app.v.log_picks.extend(paths);
                app.message = if n == 0 {
                    "Nothing to pick.".into()
                } else {
                    format!(
                        "Picked {n} {} · A acts on them (asks first), c clears.",
                        if c == 'r' { "rotated logs" } else { "logs" }
                    )
                };
                true
            }
            KeyCode::Char('c') => {
                app.v.log_picks.clear();
                app.message = "Picks cleared.".into();
                true
            }
            KeyCode::Char('A') => {
                let items = log_picked_items(app);
                if items.is_empty() {
                    app.message =
                        "Nothing picked: Space picks a log or a group, a all, r all rotated."
                            .into();
                } else {
                    confirm(app, items, false);
                }
                true
            }
            KeyCode::Enter => {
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
            KeyCode::Char('t' | 'x' | 'v') => {
                let a = log_action(app, code);
                run_or_say(app, a);
                true
            }
            KeyCode::Char('z') => {
                let a = log_compress(app);
                run_or_say(app, a);
                true
            }
            _ => false,
        },
        PROJECTS => match code {
            KeyCode::Enter | KeyCode::Right => {
                match proj_rows(app).get(app.sel[PROJECTS]) {
                    Some(ProjRow::Folder(k, _)) => {
                        let k = k.clone();
                        if !app.v.proj_open.remove(&k) {
                            app.v.proj_open.insert(k);
                        }
                    }
                    Some(ProjRow::Small(k, ..)) => {
                        let k = k.clone();
                        app.v.small_open.insert(k);
                    }
                    Some(ProjRow::Project(i, _)) => {
                        let i = *i;
                        app.open_project(i);
                    }
                    None => {}
                }
                true
            }
            KeyCode::Char(' ') => {
                let rows = proj_rows(app);
                match rows.get(app.sel[PROJECTS]) {
                    Some(ProjRow::Small(k, ..)) => {
                        let k = k.clone();
                        app.v.small_open.insert(k);
                    }
                    Some(r) => {
                        let m = proj_row_members(r);
                        proj_toggle(app, &m);
                        app.sel[PROJECTS] = (app.sel[PROJECTS] + 1).min(rows.len() - 1);
                    }
                    None => {}
                }
                true
            }
            KeyCode::Char('a') => {
                let all: Vec<usize> = proj_rows(app).iter().flat_map(proj_row_members).collect();
                for i in all {
                    let p = app.data.projects[i].path.clone();
                    app.v.proj_picks.insert(p);
                }
                let (n, b) = picked_summary(app);
                app.message = format!(
                    "Picked {n} projects ({} build output). A cleans them (asks first), c clears.",
                    human(b as i64)
                );
                true
            }
            KeyCode::Char('c') => {
                app.v.proj_picks.clear();
                app.message = "Project picks cleared.".into();
                true
            }
            KeyCode::Char('A') => {
                let items = picked_project_items(app);
                if items.is_empty() {
                    app.message = if app.v.proj_picks.is_empty() {
                        "Pick projects with Space (a picks all) first.".into()
                    } else {
                        "The picked projects have no build output to clean.".into()
                    };
                } else {
                    let bytes = items.iter().map(|i| i.frees).sum();
                    app.overlay = Overlay::ApplyProject { items, bytes };
                }
                true
            }
            _ => false,
        },
        HISTORY => match code {
            KeyCode::Char('u') => {
                ask_restore(app);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// `u` in History: restore the selected action from quarantine (asks).
fn ask_restore(app: &mut App) {
    let Some(h) = app.v.history.get(app.sel[HISTORY]) else {
        return;
    };
    match &h.qid {
        Some(id) if app.v.q_ids.contains(id) => {
            app.overlay = Overlay::Restore {
                id: id.clone(),
                what: h.what.clone(),
            };
        }
        Some(id) => {
            app.message = format!("{id} is no longer in quarantine (restored or purged).");
        }
        None => {
            app.message =
                "Only actions moved to quarantine can be restored; this one was not.".into();
        }
    }
}

/// Restore a quarantined entry (after the confirmation).
pub(super) fn restore(app: &mut App, id: &str) {
    if !app.is_root() {
        return;
    }
    app.message = match crate::quarantine::find(id)
        .and_then(|e| crate::quarantine::restore(&e).map(|n| (n, e)))
    {
        Ok((n, e)) => format!(
            "Restored {} ({n} item{}): {}. R rescans.",
            e.id,
            if n == 1 { "" } else { "s" },
            e.origin_text()
        ),
        Err(e) => format!("Not restored: {e:#}"),
    };
    app.v.history_at = None;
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
        assert_eq!(app.v.img_picks.len(), 3, "picks kept while confirm is open");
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
        term.draw(|f| super::draw_docker(f, &app, f.area()))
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

    fn proj(path: &str, total: u64, arts: &[(&str, u64)]) -> Project {
        Project {
            path: path.into(),
            kinds: vec!["node"],
            total,
            artifacts: arts.iter().map(|(_, b)| *b).sum(),
            artifact_dirs: arts.iter().map(|(d, b)| (d.to_string(), *b)).collect(),
            git: 0,
            last_activity: 0,
            name: path.rsplit('/').next().unwrap().into(),
            description: String::new(),
            branch: None,
            remote: None,
            components: vec![],
        }
    }

    #[test]
    fn same_named_projects_show_their_folder() {
        let mut app = App::new("/");
        let mut a = proj("/home/dux-123", 1, &[]);
        let mut b = proj("/home/dux-123-cli", 1, &[]);
        a.name = "dux".into();
        b.name = "dux".into();
        let c = proj("/srv/app", 1, &[]);
        let mut d = proj("/srv/x", 1, &[]);
        d.name = String::new();
        app.data.projects = vec![a, b, c, d];
        assert_eq!(proj_label(&app, 0), "dux · dux-123");
        assert_eq!(proj_label(&app, 1), "dux · dux-123-cli");
        assert_eq!(proj_label(&app, 2), "app");
        assert_eq!(proj_label(&app, 3), "x");
    }

    #[test]
    fn projects_group_by_folder_and_multi_select_builds_confirmed_items() {
        let press = |app: &mut App, c: KeyCode| {
            crate::ui::key(app, c, crossterm::event::KeyModifiers::NONE);
        };
        let mut app = App::new("/");
        app.loading = false;
        app.tab = PROJECTS;
        app.protected = vec!["/root/w/c-2/target/keep".into()];
        app.data.projects = vec![
            proj(
                "/root/w/c-1",
                5 << 20,
                &[("/root/w/c-1/node_modules", 3 << 20)],
            ),
            proj("/root/w/c-2", 4 << 20, &[("/root/w/c-2/target", 2 << 20)]),
            proj("/srv/app", 3 << 20, &[("/srv/app/dist", 1 << 20)]),
            proj("/opt/tiny", 10, &[]),
        ];
        // A folder row for the two copies, a lone project, the small row.
        let rows = proj_rows(&app);
        assert!(matches!(&rows[0], ProjRow::Folder(k, v) if k == "/root/w" && v.len() == 2));
        assert!(matches!(rows[1], ProjRow::Project(2, false)));
        assert!(matches!(rows[2], ProjRow::Small(_, 1, 10)));
        assert_eq!(rows.len(), 3);
        // Space on the folder picks both its projects and moves down.
        app.sel[PROJECTS] = 0;
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.v.proj_picks.len(), 2);
        assert_eq!(app.sel[PROJECTS], 1);
        assert_eq!(pick_box(&app, &[0, 1]), "[x]");
        assert!(app.project_open.is_none(), "Space never opens a project");
        // A asks first, listing every folder and the total.
        press(&mut app, KeyCode::Char('A'));
        match &app.overlay {
            Overlay::ApplyProject { items, bytes } => {
                let what: Vec<&str> = items.iter().map(|i| i.what.as_str()).collect();
                assert_eq!(
                    what,
                    vec![
                        "remove /root/w/c-1/node_modules",
                        "remove /root/w/c-2/target"
                    ]
                );
                assert_eq!(*bytes, 5 << 20);
            }
            other => panic!("expected the project confirmation, got {other:?}"),
        }
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.message, "Nothing removed.");
        // c clears; a picks every visible project (not the folded small one).
        press(&mut app, KeyCode::Char('c'));
        assert!(app.v.proj_picks.is_empty());
        press(&mut app, KeyCode::Char('A'));
        assert!(matches!(app.overlay, Overlay::None), "nothing picked");
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.v.proj_picks.len(), 3);
        assert!(!app.v.proj_picks.contains("/opt/tiny"));
        // A long confirmation lists one line per project, biggest first.
        let lines = crate::ui::project_apply_lines(&app, &picked_project_items(&app));
        let firsts: Vec<&str> = lines
            .iter()
            .map(|(l, _)| l.split_whitespace().nth(1).unwrap())
            .collect();
        assert_eq!(firsts, vec!["c-1", "c-2", "app"]);
        assert!(
            lines[0].0.contains("1 folder  3 MiB  /root/w/c-1"),
            "{lines:?}"
        );
        // Space on a picked project unpicks it.
        app.sel[PROJECTS] = 1;
        press(&mut app, KeyCode::Char(' '));
        assert!(!app.v.proj_picks.contains("/srv/app"));
        assert_eq!(pick_box(&app, &[0, 1, 2]), "[-]");
        // A never-touch folder is never in the list.
        app.protected = vec!["/root/w/c-2/target".into()];
        let items = picked_project_items(&app);
        assert_eq!(items.len(), 1);
        // Enter opens the folder: its projects follow it.
        app.sel[PROJECTS] = 0;
        press(&mut app, KeyCode::Enter);
        let rows = proj_rows(&app);
        assert!(matches!(rows[1], ProjRow::Project(0, true)));
        assert!(matches!(rows[2], ProjRow::Project(1, true)));
        // The Overview names projects, never folders.
        let card = overview_rows(&app)
            .into_iter()
            .find(|g| g.screen == PROJECTS)
            .unwrap();
        assert_eq!(card.top[0].0, "c-1");
        assert!(
            card.note.starts_with("4 projects in 3 folders"),
            "{}",
            card.note
        );
    }

    #[test]
    fn projects_screen_labels_folders_and_picks() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = App::new("/");
        app.loading = false;
        app.tab = PROJECTS;
        app.data.projects = vec![
            proj("/root/w/c-1", 5 << 20, &[]),
            proj("/root/w/c-2", 4 << 20, &[]),
        ];
        app.v.proj_picks.insert("/root/w/c-1".into());
        let mut term = Terminal::new(TestBackend::new(130, 20)).unwrap();
        term.draw(|f| super::draw_projects(f, &app, f.area()))
            .unwrap();
        let buf = term.backend().buffer();
        let mut text = String::new();
        for y in 0..20 {
            for x in 0..130 {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("[-] ▸ folder /root/w"), "{text}");
        assert!(text.contains("2 projects"), "{text}");
        assert!(text.contains("1 picked"), "{text}");
    }
}
