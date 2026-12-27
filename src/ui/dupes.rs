//! Usage by group, Duplicates (f): same-content files and Docker images
//! under several tags (`crate::dupes`).
//!
//! The search starts the first time the screen opens and runs in the
//! background (R searches again); nothing waits for it. Groups start folded
//! with "N copies, X each, Y wasted"; Enter opens one. Space picks a copy
//! (on a group row: every copy but the newest), w / e pick all but the
//! newest / oldest in the group under the cursor, W / E in every group, c
//! clears, A removes the picked copies after the RISKY confirmation (D).
//! Kept copies (package files, system folders, never-touch, open files,
//! Docker volumes and container layers) are shown but cannot be picked, and
//! one copy of each group always stays.

use super::*;
use crate::dupes::{Group, ImageDup, Progress, Report};
use std::collections::BTreeSet;

#[derive(Default)]
pub struct State {
    pub report: Option<Report>,
    rx: Option<Receiver<Report>>,
    progress: Option<Arc<Progress>>,
    /// Picked copies by path; picked tags as "id\ttag".
    pub picks: BTreeSet<String>,
    pub tag_picks: BTreeSet<String>,
    /// Opened groups (by hash) and images (by id).
    open: BTreeSet<String>,
}

impl State {
    pub fn searching(&self) -> bool {
        self.rx.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Row {
    Group(usize),
    Copy(usize, usize),
    Image(usize),
    Tag(usize, usize),
    Dangling,
}

/// Start a search of the browsed disk, unless one ran or runs.
pub(super) fn ensure_started(app: &mut App) {
    if app.dupes.report.is_none() && app.dupes.rx.is_none() {
        start(app);
    }
}

/// Search again (R), when this screen was used.
pub(super) fn restart(app: &mut App) {
    if app.dupes.report.is_some() || app.dupes.rx.is_some() {
        start(app);
    }
}

fn start(app: &mut App) {
    if let Some(p) = &app.dupes.progress {
        p.cancel.store(true, Ordering::Relaxed);
    }
    let root = app.root.clone();
    let o = crate::dupes::Options {
        docker: root == "/",
        root,
        ..Default::default()
    };
    let p = Arc::new(Progress::default());
    app.dupes.progress = Some(p.clone());
    let (tx, rx) = channel();
    if !cfg!(test) {
        std::thread::spawn(move || {
            let _ = tx.send(crate::dupes::search(&o, &p));
        });
    }
    app.dupes.rx = Some(rx);
}

/// Take a finished search.
pub(super) fn poll(app: &mut App) {
    let Some(rx) = &app.dupes.rx else { return };
    let Ok(r) = rx.try_recv() else { return };
    app.dupes.rx = None;
    app.dupes.progress = None;
    if r.stopped {
        return;
    }
    // Picks of copies that are no longer listed are dropped.
    let paths: BTreeSet<String> = r
        .groups
        .iter()
        .flat_map(|g| g.copies.iter().map(|c| c.path.clone()))
        .collect();
    app.dupes.picks.retain(|p| paths.contains(p));
    let tags: BTreeSet<String> = r
        .images
        .iter()
        .flat_map(|d| d.tags.iter().map(move |t| tag_key(d, t)))
        .collect();
    app.dupes.tag_picks.retain(|t| tags.contains(t));
    app.dupes.report = Some(r);
    app.clamp_sel(DUPES);
}

/// After a job: removed copies and tags leave the lists at once.
pub(super) fn after_job(app: &mut App, job: &views::Job) {
    let Some(r) = app.dupes.report.as_mut() else {
        return;
    };
    let mut gone: BTreeSet<String> = BTreeSet::new();
    let mut untagged: BTreeSet<String> = BTreeSet::new();
    for (item, step) in job.items.iter().zip(&job.steps) {
        if !matches!(step, views::Step::Done(_)) {
            continue;
        }
        if let Action::RemoveDuplicate { path, dup } = &item.action {
            match &**dup {
                crate::dupes::Removal::File { .. } => {
                    gone.insert(path.to_string_lossy().into_owned());
                }
                crate::dupes::Removal::Tag { id, tag, .. } => {
                    untagged.insert(format!("{id}\t{tag}"));
                }
            }
        }
    }
    if gone.is_empty() && untagged.is_empty() {
        return;
    }
    for g in &mut r.groups {
        g.copies.retain(|c| !gone.contains(&c.path));
    }
    r.groups.retain(|g| g.copies.len() > 1);
    r.groups.sort_by_key(|g| std::cmp::Reverse(g.wasted()));
    for d in &mut r.images {
        let id = d.id.clone();
        d.tags.retain(|t| !untagged.contains(&format!("{id}\t{t}")));
    }
    r.images.retain(|d| d.tags.len() > 1);
    app.dupes.picks.retain(|p| !gone.contains(p));
    app.dupes.tag_picks.retain(|t| !untagged.contains(t));
    app.clamp_sel(DUPES);
}

fn tag_key(d: &ImageDup, tag: &str) -> String {
    format!("{}\t{tag}", d.id)
}

fn rows_of(app: &App) -> Vec<Row> {
    let Some(r) = &app.dupes.report else {
        return Vec::new();
    };
    let mut v = Vec::new();
    for (gi, g) in r.groups.iter().enumerate() {
        v.push(Row::Group(gi));
        if app.dupes.open.contains(&g.hash) {
            v.extend((0..g.copies.len()).map(|ci| Row::Copy(gi, ci)));
        }
    }
    for (ii, d) in r.images.iter().enumerate() {
        v.push(Row::Image(ii));
        if app.dupes.open.contains(&d.id) {
            v.extend((0..d.tags.len()).map(|ti| Row::Tag(ii, ti)));
        }
    }
    if r.dangling.0 > 0 {
        v.push(Row::Dangling);
    }
    v
}

pub(super) fn rows(app: &App) -> usize {
    rows_of(app).len()
}

/// The picked copies of a group, as indexes.
fn picked_in(app: &App, g: &Group) -> Vec<usize> {
    (0..g.copies.len())
        .filter(|&i| app.dupes.picks.contains(&g.copies[i].path))
        .collect()
}

/// (count, bytes) of everything picked.
fn picked(app: &App) -> (usize, u64) {
    let Some(r) = &app.dupes.report else {
        return (0, 0);
    };
    let files = r
        .groups
        .iter()
        .flat_map(|g| g.copies.iter())
        .filter(|c| app.dupes.picks.contains(&c.path));
    let (n, b) = files.fold((0, 0), |(n, b), c| (n + 1, b + c.bytes));
    (n + app.dupes.tag_picks.len(), b)
}

/// Pick these copies of group `gi` instead of what was picked in it.
fn set_group(app: &mut App, gi: usize, idx: &[usize]) {
    let Some(g) = app.dupes.report.as_ref().and_then(|r| r.groups.get(gi)) else {
        return;
    };
    let all: Vec<String> = g.copies.iter().map(|c| c.path.clone()).collect();
    let want: Vec<String> = idx.iter().map(|&i| g.copies[i].path.clone()).collect();
    for p in all {
        app.dupes.picks.remove(&p);
    }
    app.dupes.picks.extend(want);
}

/// w / e (one group) and W / E (every group): all but the newest / oldest.
fn pick_all_but(app: &mut App, newest: bool, only: Option<usize>) {
    let Some(r) = &app.dupes.report else { return };
    let plan: Vec<(usize, Vec<usize>)> = r
        .groups
        .iter()
        .enumerate()
        .filter(|(gi, _)| only.is_none_or(|o| o == *gi))
        .map(|(gi, g)| (gi, g.all_but(newest)))
        .collect();
    for (gi, idx) in &plan {
        set_group(app, *gi, idx);
    }
    let (n, b) = picked(app);
    let which = if newest { "newest" } else { "oldest" };
    app.message = if plan.iter().all(|(_, i)| i.is_empty()) {
        "Nothing to pick: the other copies are kept (shown with the reason).".into()
    } else {
        format!(
            "Picked all but the {which} copy: {n} picked, {}. A removes them (asks first), c clears.",
            human(b as i64)
        )
    };
}

/// Space on a copy: pick or unpick it; never every copy of its group.
fn toggle_copy(app: &mut App, gi: usize, ci: usize) {
    let Some(g) = app.dupes.report.as_ref().and_then(|r| r.groups.get(gi)) else {
        return;
    };
    let c = &g.copies[ci];
    if app.dupes.picks.remove(&c.path) {
        return;
    }
    if let Some(why) = &c.kept {
        app.message = format!("{} is kept ({why}) and cannot be picked.", c.shown);
        return;
    }
    let mut after = picked_in(app, g);
    after.push(ci);
    let stays = (0..g.copies.len())
        .any(|i| !after.contains(&i) && g.copies[i].place != crate::dupes::PlaceKind::Layer);
    if !stays {
        app.message =
            "One copy of each file stays (outside a container layer); unpick another first.".into();
        return;
    }
    let p = c.path.clone();
    app.dupes.picks.insert(p);
}

fn toggle_tag(app: &mut App, ii: usize, ti: usize) {
    let Some(d) = app.dupes.report.as_ref().and_then(|r| r.images.get(ii)) else {
        return;
    };
    let k = tag_key(d, &d.tags[ti]);
    if app.dupes.tag_picks.remove(&k) {
        return;
    }
    let others = d
        .tags
        .iter()
        .filter(|t| **t != d.tags[ti])
        .any(|t| !app.dupes.tag_picks.contains(&tag_key(d, t)));
    if others {
        app.dupes.tag_picks.insert(k);
    } else {
        app.message = "One tag of each image stays; unpick another first.".into();
    }
}

/// The items A applies, or why not.
fn items(app: &App) -> Result<Vec<Item>, String> {
    let Some(r) = &app.dupes.report else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for g in &r.groups {
        let idx = picked_in(app, g);
        if !idx.is_empty() {
            out.extend(crate::dupes::removal_items(g, &idx)?);
        }
    }
    for d in &r.images {
        let picked: Vec<&String> = d
            .tags
            .iter()
            .filter(|t| app.dupes.tag_picks.contains(&tag_key(d, t)))
            .collect();
        if picked.len() >= d.tags.len() {
            return Err(format!("Every tag of image {} is picked; one stays.", d.id));
        }
        out.extend(
            picked
                .into_iter()
                .map(|t| crate::dupes::untag_item(d, t, &r.docker_root)),
        );
    }
    Ok(out)
}

/// Keys of the Duplicates screen. True when handled.
pub(super) fn key(app: &mut App, code: KeyCode) -> bool {
    let rows = rows_of(app);
    let sel = app.sel[DUPES].min(rows.len().saturating_sub(1));
    let row = rows.get(sel).copied();
    let group_of = |r: Option<Row>| match r {
        Some(Row::Group(g) | Row::Copy(g, _)) => Some(g),
        _ => None,
    };
    match code {
        KeyCode::Enter | KeyCode::Right => {
            let key = match (row, &app.dupes.report) {
                (Some(Row::Group(g)), Some(r)) => r.groups[g].hash.clone(),
                (Some(Row::Image(i)), Some(r)) => r.images[i].id.clone(),
                _ => return true,
            };
            if !app.dupes.open.remove(&key) {
                app.dupes.open.insert(key);
            }
        }
        KeyCode::Left => {
            let key = match (row, &app.dupes.report) {
                (Some(Row::Copy(g, _)), Some(r)) => r.groups[g].hash.clone(),
                (Some(Row::Tag(i, _)), Some(r)) => r.images[i].id.clone(),
                _ => return true,
            };
            app.dupes.open.remove(&key);
            let back = rows_of(app)
                .iter()
                .position(|r| matches!((r, row), (Row::Group(a), Some(Row::Copy(b, _))) | (Row::Image(a), Some(Row::Tag(b, _))) if *a == b));
            app.sel[DUPES] = back.unwrap_or(0);
        }
        KeyCode::Char(' ') => {
            match row {
                Some(Row::Copy(g, c)) => toggle_copy(app, g, c),
                Some(Row::Tag(i, t)) => toggle_tag(app, i, t),
                Some(Row::Group(g)) => {
                    let any = app
                        .dupes
                        .report
                        .as_ref()
                        .is_some_and(|r| !picked_in(app, &r.groups[g]).is_empty());
                    if any {
                        set_group(app, g, &[]);
                    } else {
                        pick_all_but(app, true, Some(g));
                    }
                }
                _ => {}
            }
            app.sel[DUPES] = (sel + 1).min(rows.len().saturating_sub(1));
        }
        KeyCode::Char(c @ ('w' | 'e')) => match group_of(row) {
            Some(g) => pick_all_but(app, c == 'w', Some(g)),
            None => app.message = "Move to a group of files first.".into(),
        },
        KeyCode::Char(c @ ('W' | 'E')) => pick_all_but(app, c == 'W', None),
        KeyCode::Char('c') => {
            app.dupes.picks.clear();
            app.dupes.tag_picks.clear();
            app.message = "Picks cleared.".into();
        }
        KeyCode::Char('A') => match items(app) {
            Ok(v) if v.is_empty() => {
                app.message =
                    "Pick copies with Space, or w / e (all but the newest / oldest), first.".into()
            }
            Ok(v) => views::confirm(app, v, true),
            Err(e) => app.message = e,
        },
        _ => return false,
    }
    true
}

/// The Overview card.
pub(super) fn overview_row(app: &App) -> views::GroupRow {
    match &app.dupes.report {
        Some(r) => views::GroupRow {
            screen: DUPES,
            name: "Duplicates",
            bytes: r.wasted(),
            top: r
                .groups
                .iter()
                .take(3)
                .map(|g| (file_name(&g.copies[0].shown), g.wasted()))
                .collect(),
            note: format!(
                "{} · {} removable",
                match r.groups.len() {
                    1 => "1 group".to_string(),
                    n => format!("{n} groups"),
                },
                human(r.removable() as i64)
            ),
        },
        None => views::GroupRow {
            screen: DUPES,
            name: "Duplicates",
            bytes: 0,
            top: Vec::new(),
            note: if app.dupes.searching() {
                "searching…".into()
            } else {
                "f searches for same-content files".into()
            },
        },
    }
}

fn file_name(p: &str) -> String {
    p.rsplit('/').next().unwrap_or(p).to_string()
}

pub(super) fn draw(f: &mut Frame, app: &App, area: Rect) {
    let now = crate::util::now_secs();
    let Some(r) = &app.dupes.report else {
        app.page.set(1);
        let text = match &app.dupes.progress {
            Some(p) => format!(
                "Searching {} for files with the same content ... {}.\nThe other views keep working; this one fills in when the search ends.",
                app.root,
                p.text()
            ),
            None => "Press R to search for files with the same content.".into(),
        };
        note_panel(f, area, "Duplicates", text);
        return;
    };
    let rows = rows_of(app);
    let (list, detail) = layout::split_detail(area, app.cls.get(), 12, 64);
    let name_w = views::fit(
        rows.iter().map(|row| match row {
            Row::Group(g) => widgets::width(&r.groups[*g].copies[0].shown) + 14,
            Row::Copy(g, c) => widgets::width(&r.groups[*g].copies[*c].shown) + 4,
            Row::Image(i) => r.images[*i].tags.join(", ").chars().count() + 4,
            Row::Tag(i, t) => r.images[*i].tags[*t].chars().count() + 4,
            Row::Dangling => 40,
        }),
        24,
        56,
    );
    let cols = [
        col(PICK, 3),
        col("copies / file", name_w).flex(),
        col("size", 10).r(),
        col("wasted / kept", 22).r().p(2),
        col("changed", 7).r().p(1),
        col("owner", 10).p(3),
    ];
    let searching = match &app.dupes.progress {
        Some(p) => format!(" · searching again: {}", p.text()),
        None => String::new(),
    };
    let title = {
        let (n, b) = picked(app);
        if n == 0 {
            "Duplicates".to_string()
        } else {
            format!("Duplicates · {n} picked · {}", human(b as i64))
        }
    };
    render_list(
        f,
        app,
        list,
        panel(
            &title,
            &format!(
                "{} · {} wasted · {} removable{searching}",
                match r.groups.len() {
                    1 => "1 group".to_string(),
                    n => format!("{n} groups"),
                },
                human(r.wasted() as i64),
                human(r.removable() as i64)
            ),
            list.width,
            true,
        ),
        ListView {
            list: Some(List::Screen(DUPES)),
            cols: &cols,
            n: rows.len(),
            sel: app.sel[DUPES],
            empty: "No files of 1 MiB or more with the same content.",
        },
        |k| match rows[k] {
            Row::Group(gi) => {
                let g = &r.groups[gi];
                let open = app.dupes.open.contains(&g.hash);
                let n = picked_in(app, g).len();
                let mark = if g.removable() == 0 {
                    " - "
                } else if n == 0 {
                    "[ ]"
                } else if n + 1 >= g.copies.len() {
                    "[x]"
                } else {
                    "[-]"
                };
                (
                    vec![
                        tx(mark),
                        tx(format!(
                            "{} {} copies · {}",
                            if open { "▾" } else { "▸" },
                            g.copies.len(),
                            file_name(&g.copies[0].shown)
                        )),
                        tx(human(g.size as i64)),
                        tx(format!("{} wasted", human(g.wasted() as i64))),
                        tx(crate::insight::age_text(g.copies[0].mtime, now)),
                        tx(""),
                    ],
                    t().strong(),
                )
            }
            Row::Copy(gi, ci) => {
                let c = &r.groups[gi].copies[ci];
                let on = app.dupes.picks.contains(&c.path);
                (
                    vec![
                        tx(match (&c.kept, on) {
                            (Some(_), _) => " - ",
                            (None, true) => "[x]",
                            (None, false) => "[ ]",
                        }),
                        tx(format!("    {}", c.shown)),
                        tx(human(c.bytes as i64)),
                        tx(c.kept
                            .clone()
                            .map(|k| format!("kept: {k}"))
                            .unwrap_or_default()),
                        tx(crate::insight::age_text(c.mtime, now)),
                        tx(c.owner.clone()),
                    ],
                    if on {
                        t().ok().add_modifier(Modifier::BOLD)
                    } else if c.kept.is_some() {
                        t().muted()
                    } else {
                        t().text()
                    },
                )
            }
            Row::Image(ii) => {
                let d = &r.images[ii];
                let open = app.dupes.open.contains(&d.id);
                (
                    vec![
                        tx(" - "),
                        tx(format!(
                            "{} image {} · {} tags",
                            if open { "▾" } else { "▸" },
                            &d.id[..d.id.len().min(12)],
                            d.tags.len()
                        )),
                        tx(human(d.size as i64)),
                        tx("untag frees nothing"),
                        tx(""),
                        tx(d.runtime),
                    ],
                    t().strong(),
                )
            }
            Row::Tag(ii, ti) => {
                let d = &r.images[ii];
                let on = app.dupes.tag_picks.contains(&tag_key(d, &d.tags[ti]));
                (
                    vec![
                        tx(if on { "[x]" } else { "[ ]" }),
                        tx(format!("    {}", d.tags[ti])),
                        tx(""),
                        tx(""),
                        tx(""),
                        tx(""),
                    ],
                    if on {
                        t().ok().add_modifier(Modifier::BOLD)
                    } else {
                        t().text()
                    },
                )
            }
            Row::Dangling => (
                vec![
                    tx(" - "),
                    tx(format!(
                        "{} dangling images (5 Cleanup removes them)",
                        r.dangling.0
                    )),
                    tx(human(r.dangling.1 as i64)),
                    tx(""),
                    tx(""),
                    tx(""),
                ],
                t().muted(),
            ),
        },
    );
    let Some(d) = detail else { return };
    let sel = app.sel[DUPES].min(rows.len().saturating_sub(1));
    let mut lines: Vec<Line<'static>> = Vec::new();
    match rows.get(sel).copied() {
        Some(Row::Group(gi)) => {
            let g = &r.groups[gi];
            lines.push(kv("group", crate::dupes::summary(g)));
            lines.push(kv(
                "removable",
                format!(
                    "{} (one copy always stays)",
                    human(g.removable() as i64)
                ),
            ));
            lines.push(kv("sha256", g.hash[..16.min(g.hash.len())].to_string()));
            for c in g.copies.iter().take(6) {
                lines.push(Line::styled(
                    format!(
                        "{}  {}{}",
                        crate::dupes::date(c.mtime),
                        c.shown,
                        c.kept
                            .as_ref()
                            .map(|k| format!("  (kept: {k})"))
                            .unwrap_or_default()
                    ),
                    t().text(),
                ));
            }
            lines.push(Line::styled(
                "Enter shows every copy · Space or w picks all but the newest · e all but the oldest",
                t().muted(),
            ));
        }
        Some(Row::Copy(gi, ci)) => {
            let c = &r.groups[gi].copies[ci];
            lines.push(kv("file", c.shown.clone()));
            if c.shown != c.path {
                lines.push(kv("on disk", c.path.clone()));
            }
            lines.push(kv(
                "changed",
                format!("{} UTC · owner {}", crate::dupes::date(c.mtime), c.owner),
            ));
            lines.push(kv("size", human(c.bytes as i64)));
            lines.push(match &c.kept {
                Some(k) => kv("kept", format!("{k}; never offered for removal")),
                None => kv(
                    "removal",
                    "RISKY: Space picks it, A removes the picked (asks; D). The copy that stays is read again first.",
                ),
            });
        }
        Some(Row::Image(ii) | Row::Tag(ii, _)) => {
            let im = &r.images[ii];
            lines.push(kv("image", im.id.clone()));
            lines.push(kv("tags", im.tags.join(", ")));
            lines.push(kv(
                "size",
                format!("{} · {} containers", human(im.size as i64), im.containers),
            ));
            lines.push(Line::styled(
                "One image under several names. Untagging (docker image rm <repo:tag>) frees no space; the image stays while one tag remains.",
                t().muted(),
            ));
        }
        Some(Row::Dangling) => lines.push(Line::from(
            "Images left untagged by newer builds. 5 Cleanup removes the unused ones (docker image prune).",
        )),
        None => lines.push(Line::styled("No duplicates found.", t().muted())),
    }
    for n in &r.notes {
        lines.push(Line::styled(format!("Note: {n}"), t().muted()));
    }
    detail_panel(f, d, "Details", lines);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dupes::{Copy, PlaceKind};

    fn copy(path: &str, mtime: i64, kept: Option<&str>) -> Copy {
        Copy {
            path: path.into(),
            place: PlaceKind::Host,
            shown: path.into(),
            bytes: 1 << 20,
            size: 1 << 20,
            mtime,
            uid: 0,
            owner: "root".into(),
            dev: 1,
            ino: mtime as u64,
            nlink: 1,
            kept: kept.map(str::to_string),
        }
    }

    fn app_with_report() -> App {
        let mut app = App::new("/");
        app.dupes.report = Some(Report {
            groups: vec![
                Group {
                    hash: "h1".into(),
                    size: 1 << 20,
                    copies: vec![
                        copy("/srv/a", 3, None),
                        copy("/srv/b", 2, None),
                        copy("/usr/c", 1, Some("system folder")),
                    ],
                },
                Group {
                    hash: "h2".into(),
                    size: 1 << 20,
                    copies: vec![copy("/srv/x", 5, None), copy("/srv/y", 4, None)],
                },
            ],
            images: vec![ImageDup {
                runtime: "docker",
                id: "abc".into(),
                size: 10,
                containers: 0,
                tags: vec!["a:1".into(), "a:2".into()],
            }],
            ..Default::default()
        });
        app.tab = DUPES;
        app
    }

    fn press(app: &mut App, c: KeyCode) {
        super::super::key(app, c, KeyModifiers::NONE);
    }

    #[test]
    fn picks_keep_one_copy_and_kept_copies_cannot_be_picked() {
        let mut app = app_with_report();
        assert_eq!(rows(&app), 3, "two folded groups and one image");
        press(&mut app, KeyCode::Enter);
        assert_eq!(rows(&app), 6);
        // Group row: Space picks all but the newest.
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(
            app.dupes.picks.iter().cloned().collect::<Vec<_>>(),
            vec!["/srv/b".to_string()]
        );
        // The kept copy cannot be picked.
        app.sel[DUPES] = 3;
        press(&mut app, KeyCode::Char(' '));
        assert!(!app.dupes.picks.contains("/usr/c"));
        assert!(app.message.contains("kept"), "{}", app.message);
        // Picking a too leaves only the kept copy: allowed (it stays).
        app.sel[DUPES] = 1;
        press(&mut app, KeyCode::Char(' '));
        assert!(app.dupes.picks.contains("/srv/a"));
        // Second group: pick both copies, the second is refused.
        app.sel[DUPES] = 4;
        press(&mut app, KeyCode::Enter);
        app.sel[DUPES] = 5;
        press(&mut app, KeyCode::Char(' '));
        app.sel[DUPES] = 6;
        press(&mut app, KeyCode::Char(' '));
        assert!(app.dupes.picks.contains("/srv/x"));
        assert!(!app.dupes.picks.contains("/srv/y"), "one copy stays");
        // E: all but the oldest everywhere.
        press(&mut app, KeyCode::Char('E'));
        assert!(app.dupes.picks.contains("/srv/a") && app.dupes.picks.contains("/srv/b"));
        assert!(app.dupes.picks.contains("/srv/x") && !app.dupes.picks.contains("/srv/y"));
        // A asks first, RISKY.
        press(&mut app, KeyCode::Char('A'));
        match &app.overlay {
            Overlay::ApplyFixes { items, risky, .. } => {
                assert!(*risky);
                assert_eq!(items.len(), 3);
            }
            o => panic!("{o:?}"),
        }
        app.overlay = Overlay::None;
        press(&mut app, KeyCode::Char('c'));
        assert!(app.dupes.picks.is_empty());
    }

    #[test]
    fn one_tag_of_each_image_stays_and_jobs_update_the_list() {
        let mut app = app_with_report();
        app.sel[DUPES] = 2;
        press(&mut app, KeyCode::Enter);
        app.sel[DUPES] = 3;
        press(&mut app, KeyCode::Char(' '));
        app.sel[DUPES] = 4;
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.dupes.tag_picks.len(), 1, "one tag stays");
        // A finished job drops what it removed.
        let r = app.dupes.report.clone().unwrap();
        let mut items = crate::dupes::removal_items(&r.groups[1], &[1]).unwrap();
        items.push(crate::dupes::untag_item(&r.images[0], "a:1", ""));
        let job = views::Job::finished(items, vec![views::Step::Done(0), views::Step::Done(0)]);
        app.dupes.picks.insert("/srv/y".into());
        after_job(&mut app, &job);
        let r = app.dupes.report.as_ref().unwrap();
        assert_eq!(r.groups.len(), 1, "a group of one copy is gone");
        assert!(r.images.is_empty(), "an image with one tag left is gone");
        assert!(app.dupes.picks.is_empty() && app.dupes.tag_picks.is_empty());
    }

    #[test]
    fn the_screen_draws_at_every_size() {
        let mut app = app_with_report();
        app.dupes.open.insert("h1".into());
        app.dupes.open.insert("abc".into());
        for (w, h) in [(80, 24), (120, 40), (200, 55)] {
            app.cls.set(layout::class(w));
            let mut term = Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw(f, &app, f.area())).unwrap();
            let text: String = term
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(text.contains("Duplicates"), "{w}x{h}");
            assert!(text.contains("3 copies"), "{w}x{h}");
        }
        // No report yet: a note, never a blocked screen.
        app.dupes.report = None;
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        term.draw(|f| draw(f, &app, f.area())).unwrap();
    }

    fn screen_text(app: &App, w: u16, h: u16) -> String {
        app.cls.set(layout::class(w));
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app, f.area())).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn searches_start_once_restart_and_finished_reports_arrive() {
        let mut app = App::new("/");
        assert!(!app.dupes.searching());
        assert_eq!(overview_row(&app).note, "f searches for same-content files");
        restart(&mut app);
        assert!(
            !app.dupes.searching(),
            "R does nothing before the first search"
        );
        ensure_started(&mut app);
        assert!(app.dupes.searching());
        assert_eq!(overview_row(&app).note, "searching…");
        let first = app.dupes.progress.clone().unwrap();
        assert!(screen_text(&app, 120, 30).contains("Searching /"));
        // R again cancels the running search and starts another.
        restart(&mut app);
        assert!(first.cancel.load(Ordering::Relaxed));
        // Nothing sent yet: poll waits.
        poll(&mut app);
        assert!(app.dupes.searching());

        // A stopped search is dropped; a finished one replaces the report
        // and forgets picks that are no longer listed.
        let (tx, rx) = channel();
        app.dupes.rx = Some(rx);
        tx.send(Report {
            stopped: true,
            ..Default::default()
        })
        .unwrap();
        poll(&mut app);
        assert!(!app.dupes.searching() && app.dupes.report.is_none());
        let fresh = app_with_report().dupes.report.unwrap();
        app.dupes.picks.insert("/srv/a".into());
        app.dupes.picks.insert("/srv/gone".into());
        app.dupes.tag_picks.insert("abc\ta:1".into());
        app.dupes.tag_picks.insert("old\tx:1".into());
        let (tx, rx) = channel();
        app.dupes.rx = Some(rx);
        tx.send(fresh).unwrap();
        poll(&mut app);
        assert!(app.dupes.report.is_some());
        assert_eq!(app.dupes.picks.iter().collect::<Vec<_>>(), ["/srv/a"]);
        assert_eq!(app.dupes.tag_picks.iter().collect::<Vec<_>>(), ["abc\ta:1"]);
        let o = overview_row(&app);
        assert_eq!(o.note.split(" · ").next(), Some("2 groups"));
        assert_eq!(o.top[0].0, "a");
        // Searching again over a report shows both.
        ensure_started(&mut app);
        assert!(!app.dupes.searching(), "a report exists: no new search");
        restart(&mut app);
        assert!(screen_text(&app, 120, 30).contains("searching again"));
    }

    #[test]
    fn jobs_without_removals_or_a_report_change_nothing() {
        let mut empty = App::new("/");
        let job = views::Job::finished(vec![], vec![]);
        after_job(&mut empty, &job);
        assert!(empty.dupes.report.is_none());
        let mut app = app_with_report();
        let r = app.dupes.report.clone().unwrap();
        let items = crate::dupes::removal_items(&r.groups[1], &[1]).unwrap();
        // Not done: the copy stays listed.
        let job = views::Job::finished(items, vec![views::Step::Pending]);
        after_job(&mut app, &job);
        assert_eq!(app.dupes.report.as_ref().unwrap().groups.len(), 2);
    }

    #[test]
    fn keys_on_every_kind_of_row() {
        let mut app = app_with_report();
        app.dupes.report.as_mut().unwrap().dangling = (3, 300);
        assert_eq!(rows(&app), 4, "two groups, one image, dangling");
        // Enter / Left on the dangling row: nothing to open or close.
        app.sel[DUPES] = 3;
        assert!(key(&mut app, KeyCode::Enter));
        assert!(key(&mut app, KeyCode::Left));
        assert_eq!(app.sel[DUPES], 3);
        assert!(key(&mut app, KeyCode::Char(' ')));
        // w on a non-group row.
        app.sel[DUPES] = 2;
        key(&mut app, KeyCode::Char('w'));
        assert!(app.message.contains("group of files"), "{}", app.message);
        // A with nothing picked.
        key(&mut app, KeyCode::Char('A'));
        assert!(app.message.starts_with("Pick copies"), "{}", app.message);
        assert!(!key(&mut app, KeyCode::Char('z')));
        // Open the image; Left on a tag closes it and returns to the image.
        key(&mut app, KeyCode::Enter);
        app.sel[DUPES] = 4;
        key(&mut app, KeyCode::Char(' '));
        assert_eq!(app.dupes.tag_picks.len(), 1);
        app.sel[DUPES] = 4;
        key(&mut app, KeyCode::Char(' '));
        assert!(app.dupes.tag_picks.is_empty(), "Space again unpicks");
        app.sel[DUPES] = 4;
        key(&mut app, KeyCode::Left);
        assert_eq!(app.sel[DUPES], 2);
        assert_eq!(rows(&app), 4);
        // Every tag picked (from an older list): A refuses.
        app.dupes.tag_picks.insert("abc\ta:1".into());
        app.dupes.tag_picks.insert("abc\ta:2".into());
        key(&mut app, KeyCode::Char('A'));
        assert!(app.message.contains("Every tag"), "{}", app.message);
        app.dupes.tag_picks.clear();
        // Group row: Space picks, Space again clears the group.
        app.sel[DUPES] = 0;
        key(&mut app, KeyCode::Char(' '));
        assert_eq!(app.dupes.picks.len(), 1);
        app.sel[DUPES] = 0;
        key(&mut app, KeyCode::Char(' '));
        assert!(app.dupes.picks.is_empty());
        // Left on a copy closes its group and returns to it.
        app.sel[DUPES] = 0;
        key(&mut app, KeyCode::Enter);
        app.sel[DUPES] = 2;
        key(&mut app, KeyCode::Char(' '));
        app.sel[DUPES] = 2;
        key(&mut app, KeyCode::Char(' '));
        assert!(app.dupes.picks.is_empty(), "a picked copy unpicks");
        app.sel[DUPES] = 2;
        key(&mut app, KeyCode::Left);
        assert_eq!(app.sel[DUPES], 0);
        // A group with only kept copies: nothing to pick.
        for c in &mut app.dupes.report.as_mut().unwrap().groups[1].copies {
            c.kept = Some("open by a process".into());
        }
        app.sel[DUPES] = 1;
        key(&mut app, KeyCode::Char('e'));
        assert!(
            app.message.starts_with("Nothing to pick"),
            "{}",
            app.message
        );
        // Indexes past the lists are ignored.
        set_group(&mut app, 9, &[]);
        toggle_copy(&mut app, 9, 0);
        toggle_tag(&mut app, 9, 0);
        let mut none = App::new("/");
        pick_all_but(&mut none, true, None);
        assert_eq!(picked(&none), (0, 0));
        assert!(items(&none).unwrap().is_empty());
        assert!(rows_of(&none).is_empty());
    }

    #[test]
    fn details_for_every_row_and_pick_marks() {
        let mut app = app_with_report();
        {
            let r = app.dupes.report.as_mut().unwrap();
            r.dangling = (2, 2048);
            r.notes = vec!["Docker not searched".into()];
            r.groups[1].copies[1].shown = "volume v:/y".into();
            r.groups.push(Group {
                hash: "h3".into(),
                size: 1 << 20,
                copies: vec![
                    copy("/srv/p", 7, None),
                    copy("/srv/q", 6, None),
                    copy("/srv/r", 5, None),
                ],
            });
        }
        app.dupes
            .open
            .extend(["h1".to_string(), "h2".into(), "h3".into(), "abc".into()]);
        app.dupes
            .picks
            .extend(["/srv/b".to_string(), "/srv/q".into(), "/srv/y".into()]);
        app.dupes.tag_picks.insert("abc\ta:2".into());
        let n = rows(&app);
        assert_eq!(n, 1 + 3 + 1 + 2 + 1 + 3 + 1 + 2 + 1);
        let mut seen = String::new();
        for sel in 0..n {
            app.sel[DUPES] = sel;
            seen.push_str(&screen_text(&app, 200, 50));
        }
        for want in [
            "picked",
            "[x]",
            "[-]",
            "on disk",
            "RISKY",
            "kept: system folder",
            "One image under several names",
            "dangling images",
            "docker image prune",
            "Note: Docker not searched",
        ] {
            assert!(seen.contains(want), "{want}");
        }
        // Nothing found at all.
        app.dupes.report = Some(Report::default());
        app.sel[DUPES] = 0;
        assert!(screen_text(&app, 200, 50).contains("No duplicates found"));
        assert_eq!(overview_row(&app).bytes, 0);
        let mut one = app_with_report();
        one.dupes.report.as_mut().unwrap().groups.truncate(1);
        assert!(overview_row(&one).note.starts_with("1 group ·"));
    }
}
