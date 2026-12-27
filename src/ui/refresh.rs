//! Keeping the data fresh without blocking: after an action the views are
//! updated at once in memory (the space freed is subtracted from the
//! folder and every folder above it, removed entries are dropped, logs are
//! looked at again, Docker is collected again in the background), then only
//! the folders the action touched are walked again in the background and
//! merged when done. Nothing waits for a scan: actions stay available while
//! one runs, and every action re-checks its target when it runs anyway.

use super::{
    views::{Job, Step},
    App,
};
use crate::cleanup::Action;
use crate::walker::DirNode;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;

/// What a finished step changed on disk.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Edit {
    /// A file or folder is gone; `bytes` is what it held (used for a file;
    /// a folder's own size in the tree is used when it is there).
    Removed(PathBuf, u64),
    /// A file was made smaller by `bytes` (a truncated log).
    Shrunk(PathBuf, u64),
}

impl Edit {
    fn path(&self) -> &Path {
        match self {
            Edit::Removed(p, _) | Edit::Shrunk(p, _) => p,
        }
    }
}

/// The edits of a job's finished steps, and whether a container runtime
/// command ran (Docker then needs collecting again).
pub(super) fn edits_of(job: &Job) -> (Vec<Edit>, bool) {
    let mut out = Vec::new();
    let mut docker = false;
    for (item, step) in job.items.iter().zip(&job.steps) {
        if !matches!(step, Step::Done(_)) {
            continue;
        }
        match &item.action {
            Action::Remove { path }
            | Action::RemoveTree { path }
            | Action::RemovePicked { path, .. } => {
                out.push(Edit::Removed(path.clone(), item.frees))
            }
            Action::RemoveFiles { paths } => {
                for f in paths {
                    out.push(Edit::Removed(f.path.clone(), f.size));
                }
            }
            Action::RemoveDuplicate { path, dup } => match &**dup {
                crate::dupes::Removal::File { .. } => {
                    out.push(Edit::Removed(path.clone(), item.frees))
                }
                crate::dupes::Removal::Tag { .. } => docker = true,
            },
            Action::TailAndTruncate { path, .. } => {
                out.push(Edit::Shrunk(path.clone(), item.frees))
            }
            Action::Run { program, .. } => {
                let name = Path::new(program)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                docker |= matches!(name.as_str(), "docker" | "podman");
            }
            // The original goes; its .gz shows after the folder's re-walk.
            Action::Log(crate::logops::LogOp::Compress { file }) => {
                out.push(Edit::Removed(file.path.clone(), item.frees))
            }
            Action::Log(_) => {}
        }
    }
    (out, docker)
}

/// The job ran `journalctl --vacuum-*` successfully.
pub(super) fn vacuumed_journal(job: &Job) -> bool {
    job.items.iter().zip(&job.steps).any(|(item, step)| {
        matches!(step, Step::Done(_))
            && matches!(&item.action, Action::Run { program, args }
                if Path::new(program).file_name().is_some_and(|n| n == "journalctl")
                    && args.iter().any(|a| a.starts_with("--vacuum")))
    })
}

/// Projects after removals: a project that is gone leaves the list, a
/// removed build-output folder leaves its project, and what was freed comes
/// off the project's size. On `replay` (a newer walk's result) only the
/// removals are taken, its sizes being newer than the edits.
pub(super) fn projects_after(
    projects: &mut Vec<crate::insight::Project>,
    edits: &[Edit],
    replay: bool,
) {
    let inside =
        |p: &str, dir: &str| p == dir || p.starts_with(&format!("{}/", dir.trim_end_matches('/')));
    for e in edits {
        let p = e.path().to_string_lossy();
        let (gone, bytes) = match e {
            Edit::Removed(_, b) => (true, *b),
            Edit::Shrunk(_, b) => (false, *b),
        };
        if gone {
            projects.retain(|x| !inside(&x.path, &p));
        }
        for x in projects.iter_mut().filter(|x| inside(&p, &x.path)) {
            let mut freed = bytes;
            if gone {
                // Build-output folders at or inside what is gone leave the list.
                let before: u64 = x.artifact_dirs.iter().map(|(_, b)| b).sum();
                x.artifact_dirs.retain(|(d, _)| !inside(d, &p));
                let art: u64 = before - x.artifact_dirs.iter().map(|(_, b)| b).sum::<u64>();
                if bytes == 0 {
                    freed = art;
                }
                if !replay {
                    x.artifacts = x.artifacts.saturating_sub(art);
                }
            }
            if !replay {
                // Something inside a build-output folder got smaller.
                if let Some((_, b)) = x.artifact_dirs.iter_mut().find(|(d, _)| inside(&p, d)) {
                    *b = b.saturating_sub(bytes);
                    x.artifacts = x.artifacts.saturating_sub(bytes);
                }
            }
            if !replay {
                x.total = x.total.saturating_sub(freed);
            }
        }
    }
}

/// Apply `f` to the parent folder of `parts` (the last part is the entry's
/// name) and take the (bytes, entries) it returns off every folder above.
fn on_parent(
    n: &mut DirNode,
    parts: &[&str],
    f: &mut dyn FnMut(&mut DirNode, &str) -> (u64, u64),
) -> Option<(u64, u64)> {
    let (first, rest) = parts.split_first()?;
    let d = if rest.is_empty() {
        f(n, first)
    } else {
        let i = n
            .children
            .binary_search_by(|c| c.name.as_str().cmp(first))
            .ok()?;
        on_parent(&mut n.children[i], rest, f)?
    };
    n.total_bytes = n.total_bytes.saturating_sub(d.0);
    n.total_entries = n.total_entries.saturating_sub(d.1);
    Some(d)
}

/// Take an edit off the walk tree rooted at `root_path`: a removed folder
/// leaves its parent with its size and entries; a removed or shrunk file
/// takes its bytes off its folder; every folder above gets smaller by the
/// same. Returns the bytes taken off, or None when the path is not in it.
#[cfg(test)]
pub(super) fn edit_tree(root: &mut DirNode, root_path: &str, e: &Edit) -> Option<u64> {
    edit_tree_opts(root, root_path, e, false)
}

/// `dirs_only`: only a removed folder is taken out (safe to repeat: a
/// folder already gone is not found again); file edits are left alone.
fn edit_tree_opts(root: &mut DirNode, root_path: &str, e: &Edit, dirs_only: bool) -> Option<u64> {
    let p = e.path().to_string_lossy();
    let base = root_path.trim_end_matches('/');
    let rel = p.strip_prefix(base)?;
    if !rel.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = rel.split('/').filter(|x| !x.is_empty()).collect();
    if parts.is_empty() {
        return None;
    }
    let mut f = |n: &mut DirNode, name: &str| -> (u64, u64) {
        match e {
            Edit::Removed(_, bytes) => {
                if let Ok(i) = n.children.binary_search_by(|c| c.name.as_str().cmp(name)) {
                    let c = n.children.remove(i);
                    return (c.total_bytes, c.total_entries);
                }
                if dirs_only {
                    return (0, 0);
                }
                let take = (*bytes).min(n.own_bytes);
                n.own_bytes -= take;
                n.top_files.retain(|t| t.name != name);
                n.own_files = n.own_files.saturating_sub(1);
                (take, 1)
            }
            Edit::Shrunk(..) if dirs_only => (0, 0),
            Edit::Shrunk(_, bytes) => {
                let take = (*bytes).min(n.own_bytes);
                n.own_bytes -= take;
                if let Some(t) = n.top_files.iter_mut().find(|t| t.name == name) {
                    t.bytes = t.bytes.saturating_sub(take);
                }
                (take, 0)
            }
        }
    };
    on_parent(root, &parts, &mut f).map(|d| d.0)
}

/// The folders to walk again after these edits: each edited entry's
/// folder, without the ones inside another.
pub(super) fn folders_of(edits: &[Edit]) -> Vec<String> {
    let mut v: Vec<String> = edits
        .iter()
        .filter_map(|e| e.path().parent())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    v.sort();
    v.dedup();
    let all = v.clone();
    v.retain(|f| {
        !all.iter()
            .any(|o| o != f && (o == "/" || f.starts_with(&format!("{o}/"))))
    });
    v
}

impl App {
    /// Take edits into the data shown now: the tree, the folder listed,
    /// the logs, the Cleanup list and the picks.
    pub(super) fn apply_edits(&mut self, edits: &[Edit]) {
        self.take_edits(edits, false);
        self.walk_edits.extend(edits.iter().cloned());
    }

    /// Edits made while a full walk ran, taken into its (older) result
    /// again: removed folders, logs and suggestions only; the folders are
    /// then measured again for the rest.
    pub(super) fn replay_edits(&mut self, edits: &[Edit]) {
        self.take_edits(edits, true);
    }

    fn take_edits(&mut self, edits: &[Edit], replay: bool) {
        if edits.is_empty() {
            return;
        }
        if let Some(t) = self.data.tree.as_mut() {
            let root_path = t.root_path.clone();
            for e in edits {
                edit_tree_opts(&mut t.root, &root_path, e, replay);
            }
        }
        for e in edits {
            let p = e.path().to_string_lossy().into_owned();
            match e {
                Edit::Removed(..) => {
                    let under = format!("{}/", p.trim_end_matches('/'));
                    self.data
                        .logs
                        .retain(|l| l.path != p && !l.path.starts_with(&under));
                }
                Edit::Shrunk(..) => {
                    if let Some(l) = self.data.logs.iter_mut().find(|l| l.path == p) {
                        if let Ok(m) = std::fs::symlink_metadata(&l.path) {
                            l.bytes = m.len();
                        }
                    }
                }
            }
            self.disk_picks.remove(e.path());
            self.v.log_picks.remove(&p);
        }
        projects_after(&mut self.data.projects, edits, replay);
        // Suggestions whose target is gone (or inside what is gone).
        let gone: Vec<String> = edits
            .iter()
            .filter(|e| matches!(e, Edit::Removed(..)))
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        if !gone.is_empty() {
            let keep: Vec<bool> = self
                .data
                .fixes
                .iter()
                .map(|x| {
                    crate::fix::target_path(x).is_none_or(|t| {
                        !gone
                            .iter()
                            .any(|g| t == *g || t.starts_with(&format!("{g}/")))
                    })
                })
                .collect();
            let mut k = keep.iter();
            self.data.fixes.retain(|_| *k.next().unwrap_or(&true));
            let mut k = keep.iter();
            self.picked.retain(|_| *k.next().unwrap_or(&true));
            self.picked.resize(self.data.fixes.len(), false);
        }
        self.relist();
    }

    /// List the current folder again, the cursor staying on its entry.
    pub(super) fn relist(&mut self) {
        let keep = self.selected_entry().map(|e| e.name.clone());
        self.list_dir();
        if let Some(k) = keep {
            if let Some(i) = self.entries.iter().position(|e| e.name == k) {
                self.sel[super::BROWSE] = i;
            }
        }
        self.clamp_all();
    }

    /// Docker changed: take the removed resources off the report now and
    /// collect it again in the background.
    pub(super) fn docker_changed(&mut self, job: &Job) {
        if let Some(r) = self.data.docker.as_mut() {
            for (item, step) in job.items.iter().zip(&job.steps) {
                let (Step::Done(_), Action::Run { args, .. }) = (step, &item.action) else {
                    continue;
                };
                let a: Vec<&str> = args.iter().map(String::as_str).collect();
                match a.as_slice() {
                    ["rm", id] => r.containers.retain(|c| c.id != *id && c.name != *id),
                    ["image", "rm", x] => r.images.retain(|i| i.id != *x && i.name != *x),
                    ["volume", "rm", v] => r.volumes.retain(|x| x.name != *v),
                    _ => {}
                }
            }
        }
        self.v.prune_picks(self.data.docker.as_ref());
        self.clamp_all();
        if self.rx_docker.is_none() {
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                let _ = tx.send(crate::docker::collect().ok());
            });
            self.rx_docker = Some(rx);
            self.docker_again = true;
        }
    }

    /// After a job is closed: update what is shown at once, then walk the
    /// folders it touched again in the background.
    pub(super) fn after_job(&mut self, job: &Job) {
        let (edits, docker) = edits_of(job);
        self.apply_edits(&edits);
        super::dupes::after_job(self, job);
        if docker {
            self.docker_changed(job);
        }
        let mut folders = folders_of(&edits);
        if vacuumed_journal(job) {
            self.journal_vacuumed(job);
            folders.push("/var/log/journal".into());
        }
        let n = folders.len();
        for f in folders {
            self.rescan_folder(f, false);
        }
        self.message = match (n, docker) {
            (0, false) => "Done.".into(),
            (0, true) => "Done; Docker is being looked at again.".into(),
            (n, _) => format!(
                "Done; sizes updated, {n} folder{} being measured again in the background.",
                if n == 1 { "" } else { "s" }
            ),
        };
    }

    /// After a vacuum: show the journal at most what it was asked to keep
    /// at once, then measure it again in the background.
    fn journal_vacuumed(&mut self, job: &Job) {
        let freed: u64 = job
            .items
            .iter()
            .zip(&job.steps)
            .filter(|(i, s)| {
                matches!(s, Step::Done(_))
                    && matches!(&i.action, Action::Run { program, .. } if program.ends_with("journalctl"))
            })
            .map(|(i, _)| i.frees)
            .sum();
        self.data.journal_bytes = self.data.journal_bytes.map(|j| j.saturating_sub(freed));
        if self.journal_rx.is_none() && !cfg!(test) {
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                let _ = tx.send(crate::cleanup::journal_usage());
            });
            self.journal_rx = Some(rx);
        }
    }

    /// Walk one folder again in the background (and patch it into the
    /// sentinel's snapshot); merged into the tree by `poll_folders`.
    /// `say`: report the result in the status line.
    pub(super) fn rescan_folder(&mut self, folder: String, say: bool) {
        if self.folder_rx.iter().any(|(f, _, _)| *f == folder) {
            return;
        }
        let root = self
            .data
            .tree
            .as_ref()
            .map(|t| t.root_path.clone())
            .unwrap_or_else(|| self.root.clone());
        let base = root.trim_end_matches('/');
        if folder != root && !folder.starts_with(&format!("{base}/")) {
            return;
        }
        let (tx, rx) = channel();
        let f = folder.clone();
        std::thread::spawn(move || {
            let r = crate::walker::walk_with(&f, 1, crate::gather::report_walk_options(None))
                .ok()
                .map(|(tree, found)| {
                    if !cfg!(test) {
                        let dir = crate::sentinel::configured_snapshot_dir();
                        let _ = crate::rescan::patch(&dir, &root, &f, tree.root.clone(), found, 0);
                    }
                    tree.root
                });
            let _ = tx.send(r);
        });
        self.folder_rx.push((folder, rx, say));
    }

    /// Merge the folder walks that finished.
    pub(super) fn poll_folders(&mut self) {
        if let Some(rx) = &self.journal_rx {
            match rx.try_recv() {
                Ok(j) => {
                    if j.is_some() {
                        self.data.journal_bytes = j;
                    }
                    self.journal_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(_) => self.journal_rx = None,
            }
        }
        let mut done = Vec::new();
        self.folder_rx.retain(|(f, rx, say)| match rx.try_recv() {
            Ok(r) => {
                done.push((f.clone(), r, *say));
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(_) => false,
        });
        for (folder, node, say) in done {
            let Some(node) = node else {
                if say {
                    self.message = format!("{folder} could not be measured again.");
                }
                continue;
            };
            let after = node.total_bytes;
            let before = self.merge_folder(&folder, node);
            if say {
                self.message = match before {
                    Some(b) => format!(
                        "Updated {folder}: {} -> {}",
                        super::human(b as i64),
                        super::human(after as i64)
                    ),
                    None => format!("{folder}: not in this scan; R rescans everything"),
                };
            }
            self.relist();
        }
    }

    /// Put a freshly walked folder into the tree; its old size, or None
    /// when its parent is not in the tree.
    pub(super) fn merge_folder(&mut self, folder: &str, node: DirNode) -> Option<u64> {
        let t = self.data.tree.as_mut()?;
        let base = t.root_path.trim_end_matches('/').to_string();
        if folder.trim_end_matches('/') == base || folder == t.root_path {
            let old = t.root.total_bytes;
            let name = t.root.name.clone();
            t.root = node;
            t.root.name = name;
            return Some(old);
        }
        let rel = folder.strip_prefix(&base)?;
        let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
        crate::walker::graft(&mut t.root, &parts, node)
    }

    /// A walk or a folder scan runs in the background.
    pub(super) fn updating(&self) -> bool {
        !self.folder_rx.is_empty()
            || self.journal_rx.is_some()
            || (self.rx_docker.is_some() && self.docker_again)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::walker::FileEntry;

    fn dir(name: &str, own: u64, children: Vec<DirNode>) -> DirNode {
        let total = own + children.iter().map(|c| c.total_bytes).sum::<u64>();
        let entries = 1 + children.iter().map(|c| c.total_entries).sum::<u64>();
        DirNode {
            name: name.into(),
            own_bytes: own,
            total_bytes: total,
            total_entries: entries,
            children,
            ..Default::default()
        }
    }

    #[test]
    fn removing_and_shrinking_take_bytes_off_every_folder_above() {
        // /srv: a/b/c (folder, 300) and a/b/log (file, 100 in b's own).
        let mut c = dir("c", 300, vec![]);
        c.total_entries = 5;
        let mut b = dir("b", 150, vec![c]);
        b.top_files = vec![FileEntry {
            name: "log".into(),
            bytes: 100,
        }];
        b.own_files = 2;
        b.total_entries += 2;
        let a = dir("a", 0, vec![b]);
        let mut root = dir("", 10, vec![a]);
        assert_eq!(root.total_bytes, 460);
        let ent = root.total_entries;
        // A folder goes: its own size and entries leave every ancestor.
        let got = edit_tree(&mut root, "/srv", &Edit::Removed("/srv/a/b/c".into(), 999));
        assert_eq!(got, Some(300));
        assert_eq!(root.total_bytes, 160);
        assert_eq!(root.children[0].total_bytes, 150);
        assert_eq!(root.children[0].children[0].total_bytes, 150);
        assert!(root.children[0].children[0].children.is_empty());
        assert_eq!(root.total_entries, ent - 5);
        // A truncated log: 60 bytes off b and above.
        edit_tree(&mut root, "/srv", &Edit::Shrunk("/srv/a/b/log".into(), 60));
        let b = &root.children[0].children[0];
        assert_eq!(
            (b.own_bytes, b.total_bytes, b.top_files[0].bytes),
            (90, 90, 40)
        );
        assert_eq!(root.total_bytes, 100);
        // The file removed: its bytes, never more than the folder holds.
        edit_tree(&mut root, "/srv", &Edit::Removed("/srv/a/b/log".into(), 40));
        let b = &root.children[0].children[0];
        assert!(b.top_files.is_empty());
        assert_eq!((b.own_bytes, b.own_files), (50, 1));
        assert_eq!(root.total_bytes, 60);
        edit_tree(
            &mut root,
            "/srv",
            &Edit::Removed("/srv/a/b/x".into(), 1 << 40),
        );
        assert_eq!(root.children[0].children[0].own_bytes, 0, "saturates");
        assert_eq!(root.total_bytes, 10);
        // Not in the tree: nothing changes.
        assert_eq!(
            edit_tree(&mut root, "/srv", &Edit::Removed("/other/x".into(), 5)),
            None
        );
        assert_eq!(
            edit_tree(&mut root, "/srv", &Edit::Removed("/srvx/y".into(), 5)),
            None
        );
        assert_eq!(
            edit_tree(&mut root, "/srv", &Edit::Removed("/srv/no/such".into(), 5)),
            None
        );
        assert_eq!(root.total_bytes, 10);
        // Under /: paths are relative to the root.
        let mut r2 = dir("", 0, vec![dir("var", 0, vec![dir("log", 70, vec![])])]);
        edit_tree(&mut r2, "/", &Edit::Removed("/var/log".into(), 0));
        assert_eq!(r2.total_bytes, 0);
    }

    #[test]
    fn folders_to_walk_again_are_the_outermost_parents() {
        let e = |p: &str| Edit::Removed(p.into(), 1);
        assert_eq!(
            folders_of(&[e("/srv/a/x"), e("/srv/a/b/y"), e("/srv/c/z"), e("/srv/a/w")]),
            vec!["/srv/a".to_string(), "/srv/c".to_string()]
        );
        assert_eq!(folders_of(&[e("/x"), e("/srv/y")]), vec!["/".to_string()]);
        assert!(folders_of(&[]).is_empty());
    }
}

#[cfg(test)]
mod project_tests {
    use super::*;
    use crate::insight::Project;

    fn proj(path: &str, total: u64, dirs: &[(&str, u64)]) -> Project {
        Project {
            path: path.into(),
            kinds: vec!["Rust"],
            total,
            artifacts: dirs.iter().map(|(_, b)| b).sum(),
            artifact_dirs: dirs.iter().map(|(d, b)| (d.to_string(), *b)).collect(),
            git: 0,
            last_activity: 0,
            name: String::new(),
            description: String::new(),
            branch: None,
            remote: None,
            components: vec![],
        }
    }

    #[test]
    fn projects_follow_removals() {
        let mut ps = vec![
            proj(
                "/srv/a",
                1000,
                &[("/srv/a/target", 600), ("/srv/a/web/dist", 100)],
            ),
            proj("/srv/b", 50, &[]),
            proj("/srv/ab", 70, &[]),
        ];
        // A build-output folder is cleaned: it leaves the project with its size.
        projects_after(
            &mut ps,
            &[Edit::Removed("/srv/a/target".into(), 600)],
            false,
        );
        assert_eq!((ps[0].total, ps[0].artifacts), (400, 100));
        assert_eq!(ps[0].artifact_dirs.len(), 1);
        // A file inside the other build folder: both sizes go down.
        projects_after(
            &mut ps,
            &[Edit::Removed("/srv/a/web/dist/x.js".into(), 30)],
            false,
        );
        assert_eq!(
            (ps[0].total, ps[0].artifacts, ps[0].artifact_dirs[0].1),
            (370, 70, 70)
        );
        // A folder holding build output, size unknown (0): the folders' size is used.
        projects_after(&mut ps, &[Edit::Removed("/srv/a/web".into(), 0)], false);
        assert_eq!((ps[0].total, ps[0].artifacts), (300, 0));
        // A truncated log in a project shrinks it only.
        projects_after(&mut ps, &[Edit::Shrunk("/srv/b/app.log".into(), 20)], false);
        assert_eq!((ps[1].total, ps[1].artifacts), (30, 0));
        // On replay only removals are taken.
        let mut again = vec![proj("/srv/a", 1000, &[("/srv/a/target", 600)])];
        projects_after(
            &mut again,
            &[Edit::Removed("/srv/a/target".into(), 600)],
            true,
        );
        assert_eq!((again[0].total, again[0].artifacts), (1000, 600));
        assert!(again[0].artifact_dirs.is_empty());
        // Removing a project (or a folder of projects) drops it; /srv/ab is not inside /srv/a.
        projects_after(&mut ps, &[Edit::Removed("/srv/a".into(), 300)], false);
        assert_eq!(
            ps.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(),
            ["/srv/b", "/srv/ab"]
        );
        projects_after(&mut ps, &[Edit::Removed("/srv".into(), 0)], false);
        assert!(ps.is_empty());
    }
}
