//! Picking files and folders in Disk usage (views 1 and 2) and deleting
//! the picked ones: RISKY, so a red confirmation lists every item and the
//! total and needs the word `delete` (or the number of items) typed.
//!
//! What can never be deleted from here is refused when the confirmation
//! opens, and again by the executor at the moment of the action
//! (`cleanup::check_picked`, SAFE-5): the scanned folder itself and what is
//! outside it, system and top-level folders, never-listed places
//! (databases, swap, container and app state), never-touch paths, mount
//! points, symlinks, and anything on another filesystem than the one
//! scanned. Deleting runs through `quarantine::apply` (`Action::RemovePicked`):
//! the picks move to the quarantine of their disk (dux undo restores them)
//! unless `purge` is typed; the audit log, the kill switch and the identity
//! checks all apply.

use super::{human, theme::t, widgets::modal, App, BROWSE, MAP};
use crate::cleanup::{Action, Item, Provenance};
use ratatui::prelude::*;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A picked entry of Disk usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DiskPick {
    pub bytes: u64,
    pub is_dir: bool,
}

/// The confirmation of a delete: exactly the items shown, captured when it
/// opened (spec UI-6), and what the user has typed so far.
#[derive(Debug)]
pub(super) struct Delete {
    pub items: Vec<Item>,
    pub bytes: u64,
    /// Picked but refused: (path, why).
    pub refused: Vec<(String, String)>,
    pub typed: String,
}

/// The word that confirms a delete.
pub(super) const WORD: &str = "delete";
/// The word that deletes permanently instead of moving to quarantine.
pub(super) const PURGE: &str = "purge";

impl App {
    /// How many entries are picked and their total size.
    pub(super) fn disk_picked(&self) -> (usize, u64) {
        (
            self.disk_picks.len(),
            self.disk_picks.values().map(|p| p.bytes).sum(),
        )
    }

    /// Pick or unpick one entry of the current folder.
    pub(super) fn toggle_disk_pick(&mut self, i: usize) {
        let Some(e) = self.entries.get(i) else {
            return;
        };
        if self.disk_picks.remove(&e.path).is_none() {
            self.disk_picks.insert(
                e.path.clone(),
                DiskPick {
                    bytes: e.bytes,
                    is_dir: e.is_dir,
                },
            );
        }
    }

    /// Pick every entry in `range` of the current folder (what is visible).
    pub(super) fn pick_disk_range(&mut self, range: std::ops::Range<usize>) {
        for e in self.entries.get(range).unwrap_or(&[]) {
            self.disk_picks.insert(
                e.path.clone(),
                DiskPick {
                    bytes: e.bytes,
                    is_dir: e.is_dir,
                },
            );
        }
    }
}

/// Is a filesystem mounted at `p` or inside it?
fn mount_at_or_in(p: &str) -> bool {
    let Ok(m) = std::fs::read_to_string("/proc/self/mountinfo") else {
        // Unknown: treat as a mount, refuse.
        return true;
    };
    m.lines()
        .filter_map(|l| l.split(' ').nth(4))
        .map(crate::sentinel::unescape_mount)
        .any(|mp| mp == p || mp.starts_with(&format!("{p}/")))
}

/// Why `path` may not be deleted from Disk usage, if it may not. `root` is
/// the scanned folder (a filesystem); `protected` the never-touch list.
pub(super) fn refusal(root: &str, protected: &[String], path: &Path) -> Option<String> {
    let p = path.to_string_lossy().into_owned();
    let base = root.trim_end_matches('/');
    let inside = base.is_empty() || p.starts_with(&format!("{base}/"));
    if !inside {
        return Some(if p == root || root.starts_with(&format!("{p}/")) {
            "the scanned folder itself (or above it)".into()
        } else {
            "outside the scanned filesystem".into()
        });
    }
    if crate::cleanup::system_path(&p) {
        return Some("a system or top-level folder".into());
    }
    if crate::catalog::never(&p) {
        return Some("never deleted by dux (database, swap, container or app state)".into());
    }
    if crate::protect::covered(protected, &p) || crate::protect::conflicts(protected, &p) {
        return Some("on, inside or holding a never-touch path".into());
    }
    let m = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => return Some(format!("cannot be read: {e}")),
    };
    if m.file_type().is_symlink() {
        return Some("a symlink (delete its target where it is)".into());
    }
    if !m.is_dir() && !m.is_file() {
        return Some("not a regular file or folder".into());
    }
    let root_dev = std::fs::metadata(root).map(|r| r.dev()).ok();
    if root_dev != Some(m.dev()) {
        return Some("on another filesystem (a mount point or under one)".into());
    }
    if mount_at_or_in(&p) {
        return Some("a mount point, or has a filesystem mounted inside".into());
    }
    if let Err(e) = crate::cleanup::check_picked(path, m.dev(), m.ino()) {
        return Some(format!("{e:#}"));
    }
    None
}

/// The items to delete for the picks, and the picks refused with why.
/// A pick inside another picked folder goes with that folder.
pub(super) fn plan(app: &App) -> (Vec<Item>, Vec<(String, String)>) {
    let picked: Vec<(&PathBuf, &DiskPick)> = app.disk_picks.iter().collect();
    let dirs: Vec<&PathBuf> = picked
        .iter()
        .filter(|(_, d)| d.is_dir)
        .map(|(p, _)| *p)
        .collect();
    let mut items = Vec::new();
    let mut refused = Vec::new();
    for (path, d) in picked {
        if dirs.iter().any(|q| *q != path && path.starts_with(q)) {
            continue;
        }
        let shown = path.to_string_lossy().into_owned();
        match refusal(&app.root, &app.protected, path) {
            Some(why) => refused.push((shown, why)),
            None => {
                let Ok(m) = std::fs::symlink_metadata(path) else {
                    continue;
                };
                items.push(Item {
                    level: 4,
                    what: format!(
                        "delete {} {shown}",
                        if d.is_dir { "folder" } else { "file" }
                    ),
                    action: Action::RemovePicked {
                        path: path.clone(),
                        dev: m.dev(),
                        ino: m.ino(),
                    },
                    frees: d.bytes,
                    provenance: Provenance::Unprovenanced,
                });
            }
        }
    }
    (items, refused)
}

/// `x` in Disk usage: the picked entries (or, with none picked, the one
/// under the cursor) in a RISKY confirmation that needs typing.
pub(super) fn ask_delete(app: &mut App) {
    if app.disk_picks.is_empty() {
        let i = app.sel[BROWSE];
        app.toggle_disk_pick(i);
        if app.disk_picks.is_empty() {
            app.message = "Nothing to delete here.".into();
            return;
        }
    }
    let (items, refused) = plan(app);
    if items.is_empty() {
        app.message = match refused.first() {
            Some((p, why)) => format!("{p} cannot be deleted: {why}"),
            None => "Nothing to delete.".into(),
        };
        return;
    }
    let bytes = items.iter().map(|i| i.frees).sum();
    app.overlay = super::Overlay::Delete(Delete {
        items,
        bytes,
        refused,
        typed: String::new(),
    });
}

/// Is what was typed the confirmation?
pub(super) fn confirmed(d: &Delete) -> bool {
    let typed = d.typed.trim();
    typed == WORD || typed == d.items.len().to_string()
}

/// Keys on the delete confirmation: typing, Backspace, Enter, Esc.
/// Returns the confirmation back while it stays open.
pub(super) fn key(app: &mut App, mut d: Delete, code: crossterm::event::KeyCode) -> Option<Delete> {
    use crossterm::event::KeyCode;
    match code {
        KeyCode::Esc => {
            app.message = "Nothing deleted.".into();
            None
        }
        KeyCode::Backspace => {
            d.typed.pop();
            Some(d)
        }
        KeyCode::Char(c) if !c.is_control() => {
            if d.typed.chars().count() < 24 {
                d.typed.push(c);
            }
            Some(d)
        }
        KeyCode::Enter if confirmed(&d) => {
            app.disk_picks.clear();
            app.apply_items(d.items);
            None
        }
        KeyCode::Enter if d.typed.trim() == PURGE => {
            app.disk_picks.clear();
            app.apply_items_mode(d.items, true);
            None
        }
        KeyCode::Enter => {
            app.message = format!(
                "Type {WORD} (or {}) and press Enter to delete; Esc cancels.",
                d.items.len()
            );
            Some(d)
        }
        _ => Some(d),
    }
}

/// The red confirmation box.
pub(super) fn draw(f: &mut Frame, area: Rect, d: &Delete, q: &crate::quarantine::Note) {
    let mut lines = vec![
        Line::styled(
            format!(
                "Delete {} item{}, {}? {}",
                d.items.len(),
                if d.items.len() == 1 { "" } else { "s" },
                human(d.bytes as i64),
                if q.quarantined > 0 {
                    format!(
                        "They move to quarantine for {} days first (dux undo restores).",
                        q.days
                    )
                } else {
                    "This cannot be undone: dux keeps no copy.".into()
                }
            ),
            t().crit().add_modifier(Modifier::BOLD),
        ),
        Line::from(""),
    ];
    let room = usize::from(area.height).saturating_sub(14).clamp(3, 12);
    for x in d.items.iter().take(room) {
        lines.push(Line::from(vec![
            Span::styled(format!("  {:>10}  ", human(x.frees as i64)), t().text()),
            Span::styled(
                crate::insight::clean_text(x.what.trim_start_matches("delete "), 300),
                t().strong(),
            ),
        ]));
    }
    if d.items.len() > room {
        lines.push(Line::styled(
            format!("  ... and {} more", d.items.len() - room),
            t().muted(),
        ));
    }
    if !d.refused.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::styled(
            format!("Not deleted ({}):", d.refused.len()),
            t().warn(),
        ));
        for (p, why) in d.refused.iter().take(4) {
            lines.push(Line::styled(
                format!("  {}: {why}", crate::insight::clean_text(p, 200)),
                t().muted(),
            ));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "RISKY: dux knows nothing about these files. Each one is checked again when it is deleted.",
        t().crit(),
    ));
    for (m, pct) in &q.critical {
        lines.push(Line::styled(
            format!("{m} is {pct:.0}% full: quarantine frees nothing there until it is purged."),
            t().warn(),
        ));
    }
    lines.push(Line::from(vec![
        Span::styled("Type ", t().text()),
        Span::styled(WORD, t().strong()),
        Span::styled(
            format!(" (or {}) and press Enter · Esc cancels", d.items.len()),
            t().text(),
        ),
    ]));
    if q.quarantined > 0 {
        lines.push(Line::from(vec![
            Span::styled("Type ", t().text()),
            Span::styled(PURGE, t().strong()),
            Span::styled(" to delete permanently now (no undo)", t().text()),
        ]));
    }
    lines.push(Line::from(vec![
        Span::styled(" > ", t().accent().add_modifier(Modifier::BOLD)),
        Span::styled(d.typed.clone(), t().strong()),
        Span::styled("▏", t().accent()),
    ]));
    modal(f, area, "Delete: RISKY", lines, t().crit());
}

/// The pick mark of an entry row.
pub(super) fn mark(app: &App, path: &Path) -> &'static str {
    if app.disk_picks.contains_key(path) {
        "[x]"
    } else {
        "[ ]"
    }
}

/// The title of a Disk usage box with its picks: "N picked · size".
pub(super) fn title(app: &App, base: &str) -> String {
    match app.disk_picked() {
        (0, _) => base.to_string(),
        (n, b) => format!("{base} · {n} picked · {}", human(b as i64)),
    }
}

/// Is this a Disk usage screen (views 1 and 2)?
pub(super) fn on_disk(tab: usize) -> bool {
    matches!(tab, BROWSE | MAP)
}
