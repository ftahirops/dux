//! Rescan where it grows (spec RT-7, INT-4).
//!
//! While a disk grows fast, the files being written right now (as `dux io`
//! sees them) point at the folders that grow. Each such folder is walked on
//! its own, at the lowest priority, at most once a minute, and patched into
//! the disk's snapshot, so reports and `dux where` stay close to real time
//! for exactly what is filling the disk. A folder that grew by 1 GiB or more
//! since the snapshot is alerted with its writer, key `growing:<folder>`.

use crate::notify::{Alert, Severity};
use crate::walker::{DirNode, FoundFile};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

/// A folder is walked again at most this often.
pub const MIN_GAP: i64 = 60;
/// Growth since the snapshot that makes a folder worth an alert.
pub const ALERT_BYTES: u64 = 1 << 30;
/// Files being written are looked at this often while a disk grows fast.
const LOOK_EVERY: i64 = 15;
/// At most one rescan this often, whatever the folder.
const ANY_GAP: i64 = 30;
/// Only a file growing this fast points at a folder worth a rescan.
const MIN_FILE_RATE: f64 = (1 << 20) as f64;
/// A rescan rewrites the snapshot only when the folder changed this much.
const PATCH_MIN: u64 = 64 << 20;

struct Request {
    mount: String,
    folder: String,
    writer: String,
}

struct Done {
    mount: String,
    folder: String,
    writer: String,
    result: anyhow::Result<(DirNode, Vec<FoundFile>)>,
}

pub struct Rescanner {
    live: crate::live::Sampler,
    last_look: i64,
    walked: HashMap<String, i64>,
    alerted: HashMap<String, i64>,
    /// Each folder's size at the last full walk: (snapshot time, bytes).
    /// Patches change the snapshot, so growth is measured from here.
    baseline: HashMap<String, (i64, u64)>,
    tx: Sender<Request>,
    rx: Receiver<Done>,
    busy: bool,
    dir: PathBuf,
    last_request: i64,
}

impl Rescanner {
    pub fn new(snapshot_dir: PathBuf) -> Rescanner {
        let (tx, req_rx) = channel::<Request>();
        let (done_tx, rx) = channel::<Done>();
        let _ = std::thread::Builder::new()
            .name("dux-rescan".into())
            .spawn(move || {
                // Lowest CPU and I/O priority, like the full walks.
                // SAFETY: setpriority/ioprio_set on the calling thread.
                unsafe {
                    libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                    libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
                }
                for r in req_rx {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        crate::walker::walk_with(
                            &r.folder,
                            1,
                            crate::gather::report_walk_options(None),
                        )
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("the rescan panicked")))
                    .map(|(t, f)| (t.root, f));
                    if done_tx
                        .send(Done {
                            mount: r.mount,
                            folder: r.folder,
                            writer: r.writer,
                            result,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            });
        Rescanner {
            live: crate::live::Sampler::writers_only(MIN_FILE_RATE),
            last_look: 0,
            walked: HashMap::new(),
            alerted: HashMap::new(),
            baseline: HashMap::new(),
            tx,
            rx,
            busy: false,
            dir: snapshot_dir,
            last_request: 0,
        }
    }

    /// `growing`: mounts that grow fast now. Starts at most one rescan.
    pub fn tick(&mut self, growing: &[String], now: i64) {
        if growing.is_empty()
            || self.busy
            || now - self.last_look < LOOK_EVERY
            || now - self.last_request < ANY_GAP
        {
            return;
        }
        self.last_look = now;
        let live = self.live.sample();
        // The folder of each growing file, on a growing disk, biggest growth first.
        let mut best: Option<(f64, String, String, String)> = None;
        for f in live
            .writing
            .iter()
            .filter(|f| f.growth_bps >= MIN_FILE_RATE)
        {
            let Some((folder, _)) = f.path.rsplit_once('/') else {
                continue;
            };
            let folder = if folder.is_empty() { "/" } else { folder };
            let Some(mount) = mount_of(folder, growing) else {
                continue;
            };
            // Never walk a whole disk this way: that is the full walk's job.
            if folder == mount {
                continue;
            }
            if self.walked.get(folder).is_some_and(|t| now - *t < MIN_GAP) {
                continue;
            }
            if best.as_ref().is_none_or(|b| f.growth_bps > b.0) {
                let who = if f.unit.is_empty() {
                    format!("{} (pid {})", f.process, f.pid)
                } else {
                    format!("{} (pid {}, {})", f.process, f.pid, f.unit)
                };
                best = Some((
                    f.growth_bps,
                    folder.to_string(),
                    mount.to_string(),
                    format!("{who} at {}", crate::live::rate_text(f.growth_bps)),
                ));
            }
        }
        if let Some((_, folder, mount, writer)) = best {
            self.walked.insert(folder.clone(), now);
            self.walked.retain(|_, t| now - *t < 3600);
            if self
                .tx
                .send(Request {
                    mount,
                    folder,
                    writer,
                })
                .is_ok()
            {
                self.busy = true;
                self.last_request = now;
            }
        }
    }

    /// A finished rescan: patch it into the snapshot; an alert if the folder
    /// grew by `ALERT_BYTES` or more since the snapshot.
    pub fn collect(&mut self, host: &str, now: i64) -> Option<Alert> {
        let done = self.rx.try_recv().ok()?;
        self.busy = false;
        let (node, found) = match done.result {
            Ok(x) => x,
            Err(e) => {
                tracing::debug!(folder = %done.folder, "rescan failed: {e:#}");
                return None;
            }
        };
        let after = node.total_bytes;
        let patched = patch(&self.dir, &done.mount, &done.folder, node, found, PATCH_MIN);
        // patch() loaded the whole snapshot; give that memory back.
        crate::attrib::WalkScheduler::release_memory();
        let (old, at) = match patched {
            Ok(Some(x)) => x,
            Ok(None) => return None,
            Err(e) => {
                tracing::warn!(folder = %done.folder, "patching the snapshot failed: {e:#}");
                return None;
            }
        };
        tracing::info!(folder = %done.folder, before = old, after, "rescanned a growing folder");
        // Growth since the last full walk, not since the previous patch.
        let base = self
            .baseline
            .entry(done.folder.clone())
            .and_modify(|b| {
                if b.0 != at {
                    *b = (at, old);
                }
            })
            .or_insert((at, old))
            .1;
        self.baseline.retain(|_, (t, _)| now - *t < 3 * 3600);
        let grew = after.saturating_sub(base);
        if grew < ALERT_BYTES {
            return None;
        }
        let key = format!("growing:{}", done.folder);
        if self.alerted.get(&key).is_some_and(|t| now - *t < 600) {
            return None;
        }
        self.alerted.insert(key.clone(), now);
        let mins = ((now - at).max(60)) / 60;
        Some(Alert {
            severity: Severity::Warning,
            title: format!(
                "{} is growing fast (+{} in {mins} min)",
                done.folder,
                crate::util::human(grew as i64)
            ),
            body: format!(
                "{} now holds {} (was {} at the last full walk). Written by {}.",
                done.folder,
                crate::util::human(after as i64),
                crate::util::human(base as i64),
                done.writer
            ),
            key,
            host: host.to_string(),
        })
    }
}

/// The growing mount holding `folder` (longest prefix).
fn mount_of<'a>(folder: &str, mounts: &'a [String]) -> Option<&'a str> {
    mounts
        .iter()
        .filter(|m| {
            m.as_str() == "/"
                || folder == m.as_str()
                || folder.starts_with(&format!("{}/", m.trim_end_matches('/')))
        })
        .max_by_key(|m| m.len())
        .map(String::as_str)
}

/// Put a rescanned folder into its disk's snapshot. Returns the folder's
/// size in the snapshot before (0 if it was new) and the snapshot's time,
/// or None when there is no v2 snapshot or the folder's parent is not in it.
pub fn patch(
    dir: &std::path::Path,
    mount: &str,
    folder: &str,
    node: DirNode,
    found: Vec<FoundFile>,
    min_change: u64,
) -> anyhow::Result<Option<(u64, i64)>> {
    let Some((mut tree, mut files)) = crate::snapshot::load_full(dir, mount)? else {
        return Ok(None);
    };
    let rel = folder
        .strip_prefix(tree.root_path.trim_end_matches('/'))
        .unwrap_or(folder);
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Ok(None);
    }
    let new_total = node.total_bytes;
    let before = tree.root.find(&parts.join("/")).map(|n| n.total_bytes);
    if before.is_some_and(|b| b.abs_diff(new_total) < min_change) {
        // Not worth rewriting the snapshot; report the size it holds.
        return Ok(before.map(|b| (b, tree.started_at)));
    }
    let Some(old) = crate::walker::graft(&mut tree.root, &parts, node) else {
        return Ok(None);
    };
    let prefix = format!("{}/", folder.trim_end_matches('/'));
    files.retain(|f| !f.path.starts_with(&prefix));
    files.extend(found);
    tree.stats.entries = tree.root.total_entries;
    crate::snapshot::save_full(dir, &tree, &files)?;
    Ok(Some((old, tree.started_at)))
}

/// The mount holding `folder`, from /proc/self/mountinfo (longest prefix).
fn containing_mount(folder: &str) -> Option<String> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    crate::sentinel::parse_mountinfo(&text)
        .into_iter()
        .map(|m| m.path)
        .filter(|m| {
            m == "/"
                || folder == m.as_str()
                || folder.starts_with(&format!("{}/", m.trim_end_matches('/')))
        })
        .max_by_key(|m| m.len())
}

/// Walk only `folder` and patch it into the snapshot rooted at `root`
/// (a filesystem mount, or the walk root the snapshot was saved for).
/// Returns `(bytes_before, bytes_after)`, or `None` when the folder is not a
/// subfolder of that snapshot (use `rescan_all`).
pub fn rescan_folder_in(
    root: &str,
    folder: &str,
    dir: &std::path::Path,
) -> anyhow::Result<Option<(u64, u64)>> {
    let (tree, found) =
        crate::walker::walk_with(folder, 1, crate::gather::report_walk_options(None))?;
    let after = tree.root.total_bytes;
    let before = patch(dir, root, folder, tree.root, found, 0)?;
    Ok(before.map(|(b, _)| (b, after)))
}

/// A snapshot root that is an ancestor of `folder`, found by name (cheap
/// stat, no decoding), longest first.
fn snapshot_root_for(folder: &str, dir: &std::path::Path) -> Option<String> {
    let f = folder.trim_end_matches('/');
    let mut cuts: Vec<usize> = f.match_indices('/').map(|(i, _)| i).collect();
    cuts.sort_unstable_by(|a, b| b.cmp(a));
    for i in cuts {
        let cand = if i == 0 {
            "/".to_string()
        } else {
            f[..i].to_string()
        };
        if cand == f {
            continue;
        }
        if crate::snapshot::file_for(dir, &cand).is_file() {
            return Some(cand);
        }
    }
    None
}

/// Walk only `folder` and patch it into its filesystem's snapshot.
pub fn rescan_folder(folder: &str, dir: &std::path::Path) -> anyhow::Result<Option<(u64, u64)>> {
    let mount = snapshot_root_for(folder, dir)
        .or_else(|| containing_mount(folder))
        .ok_or_else(|| anyhow::anyhow!("cannot find the filesystem holding {folder}"))?;
    rescan_folder_in(&mount, folder, dir)
}

/// Walk the whole tree at `root` and rewrite its snapshot (what the
/// sentinel's scheduled walk does). Returns `(entries, bytes)`.
pub fn rescan_all(
    root: &str,
    dir: &std::path::Path,
    threads: usize,
    progress: Option<Arc<AtomicU64>>,
) -> anyhow::Result<(u64, u64)> {
    let (tree, found) =
        crate::walker::walk_with(root, threads, crate::gather::report_walk_options(progress))?;
    let (entries, bytes) = (tree.root.total_entries, tree.root.total_bytes);
    crate::snapshot::save_full(dir, &tree, &found)?;
    Ok((entries, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rescan_all_writes_the_snapshot_and_one_folder_patches_it() {
        let d = std::env::temp_dir().join(format!("dux-rescan-all-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("data/logs")).unwrap();
        std::fs::write(d.join("data/logs/a.log"), vec![b'x'; 10_000]).unwrap();
        let root = d.to_string_lossy().into_owned();
        let snaps = d.join("snaps");
        let (entries, _) = rescan_all(&root, &snaps, 1, None).unwrap();
        assert!(entries >= 3, "root, data and logs are counted");
        assert!(
            crate::snapshot::load_full(&snaps, &root)
                .unwrap()
                .unwrap()
                .0
                .root
                .find("data/logs/a.log")
                .is_none(),
            "files are not nodes"
        );
        // Grow one log, then rescan only its folder.
        std::fs::write(d.join("data/logs/a.log"), vec![b'x'; 3 << 20]).unwrap();
        let folder = format!("{root}/data/logs");
        let (before, after) = rescan_folder_in(&root, &folder, &snaps).unwrap().unwrap();
        assert!(after >= before + (2 << 20), "the folder grew");
        let (back, _) = crate::snapshot::load_full(&snaps, &root).unwrap().unwrap();
        assert!(back.root.find("data/logs").unwrap().total_bytes >= 3 << 20);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_rescanned_folder_is_patched_into_the_snapshot() {
        let d = std::env::temp_dir().join(format!("dux-rescan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("data/logs")).unwrap();
        std::fs::write(d.join("data/logs/a.log"), vec![b'x'; 10_000]).unwrap();
        let root = d.to_string_lossy().into_owned();
        let snaps = d.join("snaps");
        let (t, f) =
            crate::walker::walk_with(&root, 1, crate::gather::report_walk_options(None)).unwrap();
        crate::snapshot::save_full(&snaps, &t, &f).unwrap();
        // The log grows; only its folder is walked again.
        std::fs::write(d.join("data/logs/a.log"), vec![b'x'; 3 << 20]).unwrap();
        let folder = format!("{root}/data/logs");
        let (sub, found) =
            crate::walker::walk_with(&folder, 1, crate::gather::report_walk_options(None)).unwrap();
        let (old, _) = patch(&snaps, &root, &folder, sub.root, found, 0)
            .unwrap()
            .unwrap();
        assert!(old < 1 << 20);
        let (back, _) = crate::snapshot::load_full(&snaps, &root).unwrap().unwrap();
        assert!(back.root.total_bytes >= 3 << 20);
        assert!(back.root.find("data/logs").unwrap().total_bytes >= 3 << 20);
        assert_eq!(
            mount_of(&folder, &[root.clone(), "/".into()]),
            Some(root.as_str())
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
