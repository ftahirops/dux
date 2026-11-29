//! Reports from the sentinel's snapshot instead of a new walk (spec CACHE-1..5).
//!
//! The sentinel walks each disk at the lowest priority (hourly, or when it
//! grew) and saves the folder tree plus the files reports need. A report
//! asked for a path on that disk uses the snapshot when it is young enough,
//! re-checking every listed file on disk first, and walks only when there is
//! no usable snapshot or `--fresh` was given.

use crate::walker::{FoundFile, Tree, WalkStats};
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

/// Snapshots older than this are not used: the walk interval (1 h) plus
/// time for the walk itself.
pub const DEFAULT_MAX_AGE: i64 = 75 * 60;

static FRESH: AtomicBool = AtomicBool::new(false);
static MAX_AGE: AtomicI64 = AtomicI64::new(DEFAULT_MAX_AGE);

/// `--fresh`: every report in this process walks now.
pub fn set_fresh(on: bool) {
    FRESH.store(on, Ordering::Relaxed);
}

pub fn fresh() -> bool {
    FRESH.load(Ordering::Relaxed)
}

/// A snapshot used in place of a walk.
pub struct Cached {
    pub tree: Tree,
    pub found: Vec<FoundFile>,
    /// When the snapshot's walk started (Unix seconds).
    pub at: i64,
}

fn snapshot_dir() -> std::path::PathBuf {
    crate::sentinel::Settings::default().snapshot_dir
}

/// The mount point holding `path` (longest prefix), from /proc/self/mountinfo.
fn mount_of(path: &str) -> Option<String> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    crate::sentinel::parse_mountinfo(&text)
        .into_iter()
        .map(|m| m.path)
        .filter(|m| {
            m == "/" || path == m || path.starts_with(&format!("{}/", m.trim_end_matches('/')))
        })
        .max_by_key(|m| m.len())
}

/// The snapshot covering `root`, if there is a v2 one younger than the max
/// age and `--fresh` was not given.
pub fn load(root: &str, now: i64) -> Option<Cached> {
    if fresh() {
        return None;
    }
    let root = normalize(root);
    let mount = mount_of(&root)?;
    load_from(
        &snapshot_dir(),
        &mount,
        &root,
        now,
        MAX_AGE.load(Ordering::Relaxed),
    )
}

fn normalize(p: &str) -> String {
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        "/".into()
    } else {
        t.to_string()
    }
}

pub fn load_from(
    dir: &std::path::Path,
    mount: &str,
    root: &str,
    now: i64,
    max_age: i64,
) -> Option<Cached> {
    let (tree, found) = crate::snapshot::load_full(dir, mount).ok()??;
    let at = tree.started_at;
    if now - at > max_age || at > now + 60 {
        return None;
    }
    let (tree, found) = if root == tree.root_path {
        (tree, found)
    } else {
        let rel = root
            .strip_prefix(tree.root_path.trim_end_matches('/'))?
            .trim_start_matches('/');
        let node = tree.root.find(rel)?.clone();
        let prefix = format!("{root}/");
        let found: Vec<FoundFile> = found
            .into_iter()
            .filter(|f| f.path.starts_with(&prefix))
            .collect();
        let sub = Tree {
            root_path: root.to_string(),
            stats: WalkStats {
                entries: node.total_entries,
                seconds: tree.stats.seconds,
                // Owners are known for the whole disk only.
                ..WalkStats::default()
            },
            root: node,
            started_at: tree.started_at,
        };
        (sub, found)
    };
    Some(Cached {
        tree,
        found: recheck(found),
        at,
    })
}

/// Re-read every listed file (spec CACHE-3): files gone since the walk are
/// dropped, the rest get their current size, time, owner and inode.
pub fn recheck(found: Vec<FoundFile>) -> Vec<FoundFile> {
    found
        .into_iter()
        .filter_map(|mut f| {
            let m = std::fs::symlink_metadata(&f.path).ok()?;
            if !m.is_file() {
                return None;
            }
            f.bytes = m.blocks() * 512;
            f.apparent = m.len();
            f.mtime = m.mtime();
            f.uid = m.uid();
            f.dev = m.dev();
            f.ino = m.ino();
            Some(f)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::walker::DirNode;

    #[test]
    fn a_young_snapshot_is_used_with_its_subtree_and_rechecked_files() {
        let d = std::env::temp_dir().join(format!("dux-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("data/logs")).unwrap();
        let live = d.join("data/logs/app.log");
        std::fs::write(&live, vec![b'x'; 4096]).unwrap();
        let root_path = d.to_string_lossy().into_owned();
        let mut logs = DirNode {
            name: "logs".into(),
            own_bytes: 8192,
            ..DirNode::default()
        };
        logs.total_bytes = 8192;
        let mut data = DirNode {
            name: "data".into(),
            children: vec![logs],
            ..DirNode::default()
        };
        data.total_bytes = 8192;
        let mut root = DirNode {
            name: root_path.clone().into(),
            children: vec![data],
            ..DirNode::default()
        };
        root.total_bytes = 8192;
        let tree = Tree {
            root_path: root_path.clone(),
            root,
            stats: WalkStats {
                owners: vec![(0, 8192, 2)],
                ..WalkStats::default()
            },
            started_at: 1000,
        };
        let f = |p: &std::path::Path| FoundFile {
            path: p.to_string_lossy().into_owned(),
            bytes: 1,
            apparent: 1,
            mtime: 0,
            uid: 0,
            dev: 0,
            ino: 0,
        };
        let snaps = d.join("snaps");
        crate::snapshot::save_full(&snaps, &tree, &[f(&live), f(&d.join("data/logs/gone.log"))])
            .unwrap();
        // Too old: not used.
        assert!(load_from(&snaps, &root_path, &root_path, 1000 + 7200, 4500).is_none());
        // Whole disk.
        let c = load_from(&snaps, &root_path, &root_path, 1100, 4500).unwrap();
        assert_eq!(1100 - c.at, 100);
        assert_eq!(c.tree.stats.owners, vec![(0, 8192, 2)]);
        assert_eq!(c.found.len(), 1, "the vanished file is dropped");
        assert_eq!(c.found[0].apparent, 4096, "sizes are read again");
        // A folder inside it.
        let sub = format!("{root_path}/data");
        let c = load_from(&snaps, &root_path, &sub, 1100, 4500).unwrap();
        assert_eq!(c.tree.root_path, sub);
        assert_eq!(c.tree.root.total_bytes, 8192);
        assert_eq!(c.found.len(), 1);
        assert!(load_from(&snaps, &root_path, &format!("{root_path}/nope"), 1100, 4500).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
