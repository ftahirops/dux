//! Attribution: which folder, which writer, which known culprit.
//!
//! - `WalkScheduler` runs walks in the background, one at a time: a baseline
//!   walk every hour (jittered) and an early walk when a mount grows fast or
//!   an alert fires, never more often than `walk_min_gap`.
//! - Each finished walk is diffed against the previous one for that mount,
//!   saved as a snapshot, and summarised in the growth history.
//! - `Writers` samples cgroup v2 `io.stat` to name the services writing most.
//! - `CATALOG` maps well-known paths (journal, Docker, caches, crash dumps...)
//!   to a plain-language label and the safe command that frees them.
//! - A gap between statvfs "used" and the walk total points at deleted files
//!   that are still open.

use crate::notify::{Alert, Severity};
use crate::walker::{self, Change, DirNode, Tree};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

/// Known places disk space goes, with the safe fix for each.
pub struct Culprit {
    pub path: &'static str,
    pub label: &'static str,
    pub fix: &'static str,
}

pub const CATALOG: &[Culprit] = &[
    Culprit {
        path: "/var/log/journal",
        label: "systemd journal",
        fix: "journalctl --vacuum-size=1G",
    },
    Culprit {
        path: "/var/log",
        label: "system logs",
        fix: "old rotated copies and big active logs: dux logs --fix (checked items; security, database, mail and kernel logs are protected)",
    },
    Culprit {
        path: "/var/lib/docker/containers",
        label: "Docker container logs",
        fix: "big container logs: dux docker --fix truncates them in place; to cap them for good set \"log-opts\": {\"max-size\": \"100m\"} in /etc/docker/daemon.json",
    },
    Culprit {
        path: "/var/lib/docker/overlay2",
        label: "Docker images and layers",
        fix: "unused images: docker image prune -a removes every image no container uses (see dux docker, Images, which ones)",
    },
    Culprit {
        path: "/var/lib/docker/volumes",
        label: "Docker volumes (data)",
        fix: "volumes may hold databases or uploads: dux never removes named ones. Check them in dux docker, Volumes; remove one only after checking: docker volume rm NAME",
    },
    Culprit {
        path: "/var/lib/docker/buildkit",
        label: "Docker build cache",
        fix: "docker builder prune (build cache, rebuilt on the next build)",
    },
    Culprit {
        path: "/var/lib/containerd",
        label: "container images and layers (Docker's containerd store)",
        fix: "Docker images and layers: docker image prune -a removes every image no container uses; never delete files here by hand",
    },
    Culprit {
        path: "/var/cache/apt",
        label: "apt package cache",
        fix: "apt-get clean",
    },
    Culprit {
        path: "/var/cache/dnf",
        label: "dnf package cache",
        fix: "dnf clean packages",
    },
    Culprit {
        path: "/var/crash",
        label: "crash dumps",
        fix: "old crash dumps: dux fix removes them (the newest 5 are kept)",
    },
    Culprit {
        path: "/var/lib/systemd/coredump",
        label: "core dumps",
        fix: "old core dumps: dux fix removes them (the newest 5 are kept); coredumpctl list shows them",
    },
    Culprit {
        path: "/var/tmp",
        label: "temporary files",
        fix: "systemd-tmpfiles --clean (only files untouched 30+ days)",
    },
    Culprit {
        path: "/tmp",
        label: "temporary files",
        fix: "systemd-tmpfiles --clean (only files untouched 10+ days)",
    },
    Culprit {
        path: "/var/lib/snapd",
        label: "snap revisions",
        fix: "old snap revisions: dux fix removes them; to keep fewer from now on: snap set system refresh.retain=2",
    },
    Culprit {
        path: "/boot",
        label: "kernels",
        fix: "old kernels: dux fix offers them (the running one and one fallback are kept)",
    },
    Culprit {
        path: "/var/lib/kubelet",
        label: "Kubernetes pods and volumes",
        fix: "Kubernetes images: crictl rmi --prune removes images no container uses; pods and volumes are removed through kubectl, never by deleting files here",
    },
    Culprit {
        path: "/var/log/pods",
        label: "Kubernetes container logs",
        fix: "set kubelet containerLogMaxSize / containerLogMaxFiles",
    },
    Culprit {
        path: "/var/lib/rancher/k3s",
        label: "k3s images and data",
        fix: "k3s crictl rmi --prune",
    },
    Culprit {
        path: "/var/lib/mysql",
        label: "MySQL data (binary logs inside)",
        fix: "PURGE BINARY LOGS BEFORE NOW() - INTERVAL 7 DAY; set binlog_expire_logs_seconds (never delete files by hand)",
    },
    Culprit {
        path: "/var/log/mysql",
        label: "MySQL logs",
        fix: "MySQL logs: check its logrotate rule and the slow query log size",
    },
    Culprit {
        path: "/var/lib/postgresql",
        label: "PostgreSQL data (WAL inside)",
        fix: "check archive_command and unused replication slots (pg_replication_slots); never delete pg_wal by hand",
    },
    Culprit {
        path: "/var/log/postgresql",
        label: "PostgreSQL logs",
        fix: "PostgreSQL logs: check its logrotate rule and log_min_duration_statement",
    },
    Culprit {
        path: "/var/log/mongodb",
        label: "MongoDB logs",
        fix: "db.adminCommand({logRotate: 1}); check systemLog.logRotate",
    },
];

/// Caches and logs inside every home folder (/home/<user> and /root),
/// most specific first.
pub static HOME_CULPRITS: &[Culprit] = &[
    Culprit {
        path: ".cache/go-build",
        label: "Go build cache",
        fix: "go clean -cache",
    },
    Culprit {
        path: "go/pkg/mod",
        label: "Go module cache",
        fix: "go clean -modcache",
    },
    Culprit {
        path: ".cargo/registry",
        label: "Rust cargo registry",
        fix: "downloaded crates: dux fix removes ~/.cargo/registry/cache and src (downloaded again on the next build)",
    },
    Culprit {
        path: ".cache/pip",
        label: "pip cache",
        fix: "pip cache purge",
    },
    Culprit {
        path: ".cache/yarn",
        label: "yarn cache",
        fix: "yarn cache clean",
    },
    Culprit {
        path: ".npm",
        label: "npm cache",
        fix: "npm cache clean --force",
    },
    Culprit {
        path: ".local/share/pnpm",
        label: "pnpm store",
        fix: "pnpm store prune",
    },
    Culprit {
        path: ".m2/repository",
        label: "Maven repository",
        fix: "Maven repository: dux fix offers it (CAUTION: it may hold artifacts built here)",
    },
    Culprit {
        path: ".gradle/caches",
        label: "Gradle caches",
        fix: "Gradle caches: dux fix removes them (rebuilt on the next build)",
    },
    Culprit {
        path: ".pm2/logs",
        label: "pm2 logs",
        fix: "pm2 flush (empties the pm2 logs); pm2 install pm2-logrotate keeps them small",
    },
    Culprit {
        path: ".cache",
        label: "user caches",
        fix: "caches of several tools: dux fix lists the ones it knows, each with its own command",
    },
];

/// The home folder and the rest of `path`: ("/home/ann", "go/pkg/mod/x").
fn split_home(path: &str) -> Option<(String, &str)> {
    if let Some(rest) = path.strip_prefix("/root/") {
        return Some(("/root".into(), rest));
    }
    let rest = path.strip_prefix("/home/")?;
    let (user, rest) = rest.split_once('/')?;
    Some((format!("/home/{user}"), rest))
}

/// The most specific catalog entry covering `path`, if any.
pub fn culprit_for(path: &str) -> Option<&'static Culprit> {
    CATALOG
        .iter()
        .filter(|c| path == c.path || path.starts_with(&format!("{}/", c.path)))
        .max_by_key(|c| c.path.len())
        .or_else(|| {
            // Caches and logs inside /home/<user> and /root.
            let (_, rest) = split_home(path)?;
            HOME_CULPRITS
                .iter()
                .filter(|c| rest == c.path || rest.starts_with(&format!("{}/", c.path)))
                .max_by_key(|c| c.path.len())
        })
}

/// Sizes of every catalog location present in a tree, largest first.
pub fn catalog_sizes(tree: &Tree) -> Vec<(&'static Culprit, String, u64)> {
    let root = tree.root_path.trim_end_matches('/');
    let mut out = Vec::new();
    for c in CATALOG {
        let rel = if root.is_empty() {
            c.path.trim_start_matches('/').to_string()
        } else if let Some(r) = c.path.strip_prefix(root) {
            if !r.is_empty() && !r.starts_with('/') {
                continue;
            }
            r.trim_start_matches('/').to_string()
        } else {
            continue;
        };
        if let Some(n) = tree.root.find(&rel) {
            out.push((c, c.path.to_string(), n.total_bytes));
        }
    }
    // Per-user caches, whether /home is part of / or its own filesystem.
    let home = match root {
        "" => tree.root.find("home"),
        "/home" => Some(&tree.root),
        _ => None,
    };
    let mut homes: Vec<(String, &DirNode)> = Vec::new();
    if let Some(home) = home {
        homes.extend(
            home.children
                .iter()
                .map(|u| (format!("/home/{}", u.name), u)),
        );
    }
    if root.is_empty() {
        if let Some(r) = tree.root.find("root") {
            homes.push(("/root".into(), r));
        }
    }
    for (base, node) in homes {
        for c in HOME_CULPRITS {
            if let Some(n) = node.find(c.path) {
                // `.cache` counts what is left after its more specific entries.
                let inner: u64 = if c.path == ".cache" {
                    HOME_CULPRITS
                        .iter()
                        .filter(|o| o.path.starts_with(".cache/"))
                        .filter_map(|o| node.find(o.path))
                        .map(|o| o.total_bytes)
                        .sum()
                } else {
                    0
                };
                out.push((
                    c,
                    format!("{base}/{}", c.path),
                    n.total_bytes.saturating_sub(inner),
                ));
            }
        }
    }
    out.sort_by_key(|(_, _, b)| std::cmp::Reverse(*b));
    out
}

// ---------------------------------------------------------------------------
// Writers: cgroup v2 io.stat
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Writers {
    last: HashMap<String, u64>,
    last_at: i64,
    /// Bytes per second written by each cgroup over the last interval.
    pub rates: Vec<(String, f64)>,
    /// Bytes each cgroup wrote recently and when it was last seen writing,
    /// kept for `RECENT_SECS` even after the unit exited (spec RT-5).
    recent: HashMap<String, (u64, i64)>,
}

/// How long a unit's recent writes are remembered after it was last seen.
pub const RECENT_SECS: i64 = 600;

/// Parse one io.stat file: written bytes, taking the largest device line so a
/// device-mapper volume and its disk are not added together.
pub fn parse_io_stat(text: &str) -> u64 {
    text.lines()
        .filter_map(|l| {
            l.split_whitespace()
                .find_map(|f| f.strip_prefix("wbytes=")?.parse::<u64>().ok())
        })
        .max()
        .unwrap_or(0)
}

fn docker_name(id: &str) -> Option<String> {
    let cfg =
        std::fs::read_to_string(format!("/var/lib/docker/containers/{id}/config.v2.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&cfg).ok()?;
    Some(v["Name"].as_str()?.trim_start_matches('/').to_string())
}

/// "system.slice/docker-<id>.scope" -> "docker:<name>", "x.service" -> "x".
pub fn friendly_cgroup(rel: &str) -> String {
    let leaf = rel.rsplit('/').next().unwrap_or(rel);
    if let Some(id) = leaf
        .strip_prefix("docker-")
        .and_then(|s| s.strip_suffix(".scope"))
    {
        return format!(
            "docker:{}",
            docker_name(id).unwrap_or_else(|| id.chars().take(12).collect())
        );
    }
    leaf.trim_end_matches(".service")
        .trim_end_matches(".scope")
        .to_string()
}

impl Writers {
    /// Sample leaf cgroups up to three levels deep.
    pub fn sample(&mut self, now: i64) {
        let base = Path::new("/sys/fs/cgroup");
        let mut cur: HashMap<String, u64> = HashMap::new();
        fn rec(base: &Path, dir: &Path, depth: usize, cur: &mut HashMap<String, u64>) {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            let mut has_child = false;
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) && depth < 3 {
                    has_child = true;
                    rec(base, &e.path(), depth + 1, cur);
                }
            }
            if !has_child && depth > 0 {
                if let Ok(t) = std::fs::read_to_string(dir.join("io.stat")) {
                    let rel = dir
                        .strip_prefix(base)
                        .unwrap_or(dir)
                        .to_string_lossy()
                        .into_owned();
                    cur.insert(rel, parse_io_stat(&t));
                }
            }
        }
        rec(base, base, 0, &mut cur);
        let dt = (now - self.last_at).max(1) as f64;
        if self.last_at > 0 {
            let mut rates: Vec<(String, f64)> = cur
                .iter()
                .filter_map(|(k, v)| {
                    let prev = *self.last.get(k)?;
                    let d = v.saturating_sub(prev);
                    (d > 0).then(|| (k.clone(), d as f64 / dt))
                })
                .collect();
            rates.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (k, r) in &rates {
                let e = self.recent.entry(k.clone()).or_insert((0, now));
                e.0 += (*r * dt) as u64;
                e.1 = now;
            }
            rates.truncate(8);
            self.rates = rates;
        }
        self.recent
            .retain(|_, (_, seen)| now - *seen <= RECENT_SECS);
        self.last = cur;
        self.last_at = now;
    }

    /// Units that wrote the most in the last `RECENT_SECS`, including ones
    /// that have exited since: "backup (exited) 4.2 GiB in 10 min".
    pub fn recent_summary(&self, n: usize, now: i64) -> String {
        let mut v: Vec<(&String, &(u64, i64))> = self
            .recent
            .iter()
            .filter(|(_, (b, _))| *b >= 1 << 20)
            .collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1 .0));
        v.iter()
            .take(n)
            .map(|(k, (b, seen))| {
                let gone = !self.last.contains_key(*k) || now - seen > 120;
                format!(
                    "{}{} wrote {} in the last {} min",
                    friendly_cgroup(k),
                    if gone { " (exited or idle)" } else { "" },
                    crate::util::human(*b as i64),
                    RECENT_SECS / 60
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn summary(&self, n: usize) -> String {
        self.rates
            .iter()
            .take(n)
            .filter(|(_, r)| *r >= 64.0 * 1024.0)
            .map(|(k, r)| format!("{} {}/s", friendly_cgroup(k), crate::util::human(*r as i64)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

// ---------------------------------------------------------------------------
// Walk scheduling
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reason {
    Baseline,
    Growth,
    Alert(Severity),
    Startup,
}

pub struct WalkDone {
    pub mount: String,
    pub reason: Reason,
    /// The tree (its snapshot, with the files reports need, was already
    /// saved by the walk thread when one was due).
    pub tree: anyhow::Result<Tree>,
    /// Whether a snapshot was saved.
    pub saved: bool,
}

/// After a walk, on the walk thread: save the snapshot (when due), keeping
/// the previous one as .prev for `dux where`, and append the history line.
/// Big snapshots take seconds to write; the main loop never waits for it.
fn save_walk(
    dir: &Path,
    mount: &str,
    tree: &Tree,
    found: &[crate::walker::FoundFile],
    due: bool,
) -> bool {
    let mut saved = false;
    if due {
        // Link, not rename: if saving the new one fails (a full disk), the
        // current snapshot is still there.
        let cur = crate::snapshot::file_for(dir, mount);
        let prev = cur.with_extension("prev.snap");
        if cur.exists() {
            let _ = std::fs::remove_file(&prev);
            if let Err(e) = std::fs::hard_link(&cur, &prev) {
                tracing::warn!("keeping the previous snapshot failed: {e}");
            }
        }
        match crate::snapshot::save_full(dir, tree, found) {
            Ok((p, n)) => {
                tracing::info!(path = %p.display(), bytes = n, "saved folder snapshot");
                saved = true;
            }
            Err(e) => tracing::warn!("saving snapshot failed: {e:#}"),
        }
    }
    let top = walker::largest_at_depth(&tree.root, 2, 20);
    let _ = crate::snapshot::append_history(dir, tree, &top);
    saved
}

pub struct WalkScheduler {
    pub every_secs: i64,
    pub min_gap_secs: i64,
    pub trigger_bytes: u64,
    pub threads: usize,
    pub snapshot_dir: Option<PathBuf>,
    pub snapshot_every_secs: i64,
    prev: HashMap<String, Arc<Tree>>,
    last_start: HashMap<String, i64>,
    next_baseline: HashMap<String, i64>,
    used_at_last_walk: HashMap<String, u64>,
    last_snapshot: HashMap<String, i64>,
    pending_alert: HashMap<String, Severity>,
    running: Option<String>,
    tx: Sender<WalkDone>,
    rx: Receiver<WalkDone>,
    seed: u64,
    /// Saved snapshots being loaded off the main loop.
    loaded: Option<Receiver<(String, Tree)>>,
}

/// Filesystems worth walking: local block filesystems, not network or memory.
pub fn walkable(fstype: &str) -> bool {
    matches!(
        fstype,
        "ext2"
            | "ext3"
            | "ext4"
            | "xfs"
            | "btrfs"
            | "f2fs"
            | "jfs"
            | "reiserfs"
            | "zfs"
            | "bcachefs"
    )
}

impl WalkScheduler {
    pub fn new(
        every_secs: i64,
        min_gap_secs: i64,
        trigger_bytes: u64,
        threads: usize,
        snapshot_dir: Option<PathBuf>,
    ) -> WalkScheduler {
        let (tx, rx) = channel();
        WalkScheduler {
            every_secs,
            min_gap_secs,
            trigger_bytes,
            threads,
            snapshot_dir,
            snapshot_every_secs: 6 * 3600,
            prev: HashMap::new(),
            last_start: HashMap::new(),
            next_baseline: HashMap::new(),
            used_at_last_walk: HashMap::new(),
            last_snapshot: HashMap::new(),
            pending_alert: HashMap::new(),
            running: None,
            tx,
            rx,
            seed: std::process::id() as u64 ^ crate::util::now_secs() as u64,
            loaded: None,
        }
    }

    /// Load saved snapshots so the first diff after a restart has a
    /// baseline, on a thread of its own: decoding big snapshots
    /// takes seconds and must not hold up the sentinel's main loop (its
    /// watchdog). Each one is taken in by the next `poll` or `collect`,
    /// unless a newer walk already finished.
    pub fn load_snapshots_async(&mut self, mounts: &[String]) {
        let Some(dir) = self.snapshot_dir.clone() else {
            return;
        };
        let (tx, rx) = channel();
        let mounts = mounts.to_vec();
        let started = crate::util::spawn_named("dux-snapload", move || {
            for m in mounts {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::snapshot::load(&dir, &m)
                }));
                if let Ok(Ok(Some(t))) = r {
                    if tx.send((m, pruned(&t))).is_err() {
                        return;
                    }
                }
            }
        });
        match started {
            Ok(_) => self.loaded = Some(rx),
            Err(e) => tracing::warn!("cannot load snapshots in the background: {e}"),
        }
    }

    fn take_loaded(&mut self) {
        let Some(rx) = &self.loaded else { return };
        loop {
            match rx.try_recv() {
                Ok((m, t)) => {
                    self.prev.entry(m).or_insert_with(|| Arc::new(t));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.loaded = None;
                    return;
                }
            }
        }
    }

    /// Forget everything about a mount that is gone.
    pub fn forget(&mut self, mount: &str) {
        self.prev.remove(mount);
        self.last_start.remove(mount);
        self.next_baseline.remove(mount);
        self.used_at_last_walk.remove(mount);
        self.last_snapshot.remove(mount);
        self.pending_alert.remove(mount);
    }

    /// Mounts with any state (tests).
    #[cfg(test)]
    pub fn known(&self, mount: &str) -> bool {
        self.prev.contains_key(mount)
            || self.last_start.contains_key(mount)
            || self.pending_alert.contains_key(mount)
    }

    fn jitter(&mut self, secs: i64) -> i64 {
        // xorshift; spreads baseline walks between 3/4 and 5/4 of the interval.
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        let span = (secs / 2).max(1) as u64;
        secs * 3 / 4 + (self.seed % span) as i64
    }

    /// Ask for an early walk because an alert fired on this mount.
    pub fn note_alert(&mut self, mount: &str, sev: Severity) {
        if matches!(sev, Severity::Warning | Severity::Critical) {
            let e = self.pending_alert.entry(mount.to_string()).or_insert(sev);
            if sev > *e {
                *e = sev;
            }
        }
    }

    /// Start at most one walk if one is due. `used` is statvfs used bytes per mount.
    pub fn poll(&mut self, now: i64, used: &[(String, u64)]) {
        self.take_loaded();
        if self.running.is_some() {
            return;
        }
        let mut pick: Option<(String, Reason)> = None;
        for (m, u) in used {
            let since = now - self.last_start.get(m).copied().unwrap_or(i64::MIN / 2);
            let gap_ok = since >= self.min_gap_secs;
            let reason = if !self.last_start.contains_key(m) {
                Some(Reason::Startup)
            } else if let Some(&sev) = self.pending_alert.get(m).filter(|_| gap_ok) {
                Some(Reason::Alert(sev))
            } else if gap_ok
                && u.saturating_sub(self.used_at_last_walk.get(m).copied().unwrap_or(*u))
                    >= self.trigger_bytes
            {
                Some(Reason::Growth)
            } else if now >= self.next_baseline.get(m).copied().unwrap_or(i64::MAX) {
                Some(Reason::Baseline)
            } else {
                None
            };
            if let Some(r) = reason {
                let better = matches!(
                    (&pick, r),
                    (None, _)
                        | (
                            Some((_, Reason::Baseline)),
                            Reason::Alert(_) | Reason::Growth
                        )
                        | (Some((_, Reason::Growth)), Reason::Alert(_))
                );
                if better {
                    pick = Some((m.clone(), r));
                }
            }
        }
        let Some((mount, reason)) = pick else { return };
        self.pending_alert.remove(&mount);
        self.last_start.insert(mount.clone(), now);
        if let Some((_, u)) = used.iter().find(|(m, _)| *m == mount) {
            self.used_at_last_walk.insert(mount.clone(), *u);
        }
        let next = now + self.jitter(self.every_secs);
        self.next_baseline.insert(mount.clone(), next);
        self.running = Some(mount.clone());
        let tx = self.tx.clone();
        let threads = self.threads;
        let save_dir = self.snapshot_dir.clone();
        let save_due = self
            .last_snapshot
            .get(&mount)
            .is_none_or(|t| now - t >= self.snapshot_every_secs);
        let spawned = crate::util::spawn_named("dux-walk", move || {
            // Lowest CPU and I/O priority for the walk thread only.
            // SAFETY: setpriority/ioprio_set on the calling thread.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
            }
            // Always report back, even if the walk panics, so the
            // scheduler is never left waiting for a walk that died.
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let (t, found) =
                    walker::walk_with(&mount, threads, crate::gather::report_walk_options(None))?;
                let saved = save_dir
                    .as_deref()
                    .is_some_and(|d| save_walk(d, &mount, &t, &found, save_due));
                anyhow::Ok((t, saved))
            }))
            .unwrap_or_else(|p| {
                Err(anyhow::anyhow!(
                    "the walk thread panicked: {}",
                    crate::util::panic_text(&*p)
                ))
            });
            let (tree, saved) = match r {
                Ok((t, saved)) => (Ok(t), saved),
                Err(e) => (Err(e), false),
            };
            let _ = tx.send(WalkDone {
                mount,
                reason,
                tree,
                saved,
            });
        });
        if let Err(e) = spawned {
            tracing::warn!("cannot start a walk thread: {e}");
            self.running = None;
        }
    }

    /// Collect a finished walk, if any: returns (mount, reason, tree, changes vs previous).
    pub fn collect(&mut self, now: i64) -> Option<(String, Reason, Arc<Tree>, Vec<Change>)> {
        self.take_loaded();
        let done = self.rx.try_recv().ok()?;
        self.running = None;
        let tree = match done.tree {
            Ok(t) => Arc::new(t),
            Err(e) => {
                tracing::warn!(mount = %done.mount, "walk failed: {e:#}");
                return None;
            }
        };
        let changes = self
            .prev
            .get(&done.mount)
            .map(|p| {
                walker::diff(
                    &p.root,
                    &tree.root,
                    walker::diff_threshold(tree.root.total_bytes),
                )
            })
            .unwrap_or_default();
        if done.saved {
            self.last_snapshot.insert(done.mount.clone(), now);
        }
        tracing::info!(
            mount = %done.mount,
            reason = ?done.reason,
            entries = tree.stats.entries,
            seconds = %format!("{:.2}", tree.stats.seconds),
            rate = %format!("{:.0}/s", tree.stats.entries_per_second()),
            "walk finished"
        );
        // Only what the next diff needs stays in memory (spec INT-1).
        self.prev
            .insert(done.mount.clone(), Arc::new(pruned(&tree)));
        Some((done.mount, done.reason, tree, changes))
    }

    /// Give the walk's freed memory back to the system. glibc keeps freed
    /// heap in its per-thread arenas (70 MB after a 3.7 M-entry walk);
    /// musl returns it on its own.
    pub fn release_memory() {
        #[cfg(target_env = "gnu")]
        // SAFETY: malloc_trim only releases free heap pages.
        unsafe {
            libc::malloc_trim(0);
        }
    }

    #[cfg(test)]
    pub fn running(&self) -> bool {
        self.running.is_some()
    }
}

/// The follow-up alert that says where growth went and what to do about it.
/// The previous walk as the next diff needs it: folders of at least 1/16
/// of the diff threshold.
fn pruned(t: &Tree) -> Tree {
    Tree {
        root_path: t.root_path.clone(),
        root: walker::prune(&t.root, walker::diff_threshold(t.root.total_bytes) / 16),
        stats: t.stats.clone(),
        started_at: t.started_at,
    }
}

pub fn attribution_alert(
    host: &str,
    mount: &str,
    reason: Reason,
    tree: &Tree,
    changes: &[Change],
    statvfs_used: Option<u64>,
    writers: &str,
) -> Option<Alert> {
    let severity = match reason {
        Reason::Alert(s) => s,
        // A walk after plain growth is context, not an alert (spec MON-10):
        // it goes to the system log only. Level alerts carry the attribution.
        Reason::Growth => Severity::Info,
        Reason::Baseline | Reason::Startup => Severity::Info,
    };
    let growing: Vec<&Change> = changes.iter().filter(|c| c.delta() > 0).take(5).collect();
    let mut body = String::new();
    for c in &growing {
        let hint = culprit_for(&c.path)
            .map(|k| format!("  [{}: {}]", k.label, k.fix))
            .unwrap_or_default();
        body.push_str(&format!(
            "+{} {} (now {}){hint}\n",
            crate::util::human(c.delta()),
            c.path,
            crate::util::human(c.after as i64)
        ));
    }
    if !writers.is_empty() {
        body.push_str(&format!("writing now: {writers}\n"));
    }
    if let Some(used) = statvfs_used {
        let gap = used.saturating_sub(tree.root.total_bytes);
        // No folder to name, or space the walk cannot see: name the deleted
        // files still held open on this disk (spec RT-6).
        if gap >= (2u64 << 30).max(used / 20) || growing.is_empty() {
            let dev = std::fs::metadata(mount)
                .map(|m| std::os::unix::fs::MetadataExt::dev(&m))
                .ok();
            let held = dev.and_then(|d| {
                let all = crate::deleted::deleted_open().ok()?;
                let (total, lines) = crate::deleted::summary_on(&all, d, 3);
                (total >= 1 << 20).then_some((total, lines))
            });
            match held {
                Some((total, lines)) => body.push_str(&format!(
                    "{} is held by deleted files still open (freed when the process closes them or restarts):\n  {}\n",
                    crate::util::human(total as i64),
                    lines.join("\n  ")
                )),
                None if gap >= (2u64 << 30).max(used / 20) => {
                    // Name this disk's snapshots and reserved blocks when known.
                    let why = crate::storage::explain_gap(mount);
                    if why.is_empty() {
                        body.push_str(&format!(
                            "{} used but not found in any file (hidden under a mount point, a filesystem snapshot or reserved space)\n",
                            crate::util::human(gap as i64)
                        ));
                    } else {
                        body.push_str(&format!(
                            "{} used but not found in any file:\n  {}\n",
                            crate::util::human(gap as i64),
                            why.join("\n  ")
                        ));
                    }
                }
                None => {}
            }
        }
    }
    if body.is_empty()
        || (growing.is_empty() && matches!(reason, Reason::Baseline | Reason::Startup))
    {
        return None;
    }
    let title = match growing.first() {
        Some(c) => format!(
            "{mount}: growth is in {} (+{})",
            c.path,
            crate::util::human(c.delta())
        ),
        None => format!("{mount}: where the space is"),
    };
    Some(Alert {
        severity,
        title,
        body: body.trim_end().to_string(),
        key: format!("where:{mount}"),
        host: host.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::walker::DirNode;

    #[test]
    fn home_culprits_cover_language_caches_and_pm2_for_every_user_and_root() {
        assert_eq!(
            culprit_for("/home/ann/go/pkg/mod/x").unwrap().label,
            "Go module cache"
        );
        assert_eq!(
            culprit_for("/root/.cache/go-build/ab").unwrap().label,
            "Go build cache"
        );
        assert_eq!(
            culprit_for("/home/bob/.cache/other").unwrap().label,
            "user caches"
        );
        assert_eq!(
            culprit_for("/home/bob/.pm2/logs/app-out.log")
                .unwrap()
                .label,
            "pm2 logs"
        );
        assert_eq!(
            culprit_for("/var/lib/postgresql/16/main/pg_wal")
                .unwrap()
                .label,
            "PostgreSQL data (WAL inside)"
        );
        assert!(culprit_for("/home/bob/projects/x").is_none());
        let gb = node("go-build", 7 << 20, vec![]);
        let other = node("misc", 2 << 20, vec![]);
        let cache = node(".cache", 0, vec![gb, other]);
        let root_home = node("root", 0, vec![cache]);
        let t = tree("/", node("/", 0, vec![root_home]));
        let found = catalog_sizes(&t);
        let get = |p: &str| found.iter().find(|(_, q, _)| q == p).map(|(_, _, b)| *b);
        assert_eq!(get("/root/.cache/go-build"), Some(7 << 20));
        assert_eq!(
            get("/root/.cache"),
            Some(2 << 20),
            "user caches count what is left"
        );
    }

    #[test]
    fn culprit_lookup_prefers_the_most_specific_entry() {
        assert_eq!(
            culprit_for("/var/log/journal/abc").unwrap().label,
            "systemd journal"
        );
        assert_eq!(culprit_for("/var/log/nginx").unwrap().label, "system logs");
        assert_eq!(
            culprit_for("/var/lib/docker/containers/x").unwrap().label,
            "Docker container logs"
        );
        assert_eq!(
            culprit_for("/home/ann/.cache/pip").unwrap().label,
            "pip cache"
        );
        assert!(culprit_for("/srv/data").is_none());
        assert!(
            culprit_for("/var/logs-archive").is_none(),
            "prefix must end at a path boundary"
        );
    }

    #[test]
    fn io_stat_takes_the_largest_device_line() {
        let t = "8:0 rbytes=1 wbytes=500 rios=1 wios=2\n252:0 rbytes=1 wbytes=500 rios=1 wios=2\n7:3 wbytes=20\n";
        assert_eq!(parse_io_stat(t), 500);
        assert_eq!(parse_io_stat(""), 0);
        assert_eq!(friendly_cgroup("system.slice/nginx.service"), "nginx");
        assert_eq!(
            friendly_cgroup("user.slice/user-0.slice/session-3.scope"),
            "session-3"
        );
    }

    #[test]
    fn writers_sampling_does_not_panic() {
        let mut w = Writers::default();
        w.sample(100);
        w.sample(110);
        let _ = w.summary(3);
    }

    fn tree(path: &str, root: DirNode) -> Tree {
        Tree {
            root_path: path.into(),
            root,
            stats: Default::default(),
            started_at: 0,
        }
    }

    fn node(name: &str, own: u64, children: Vec<DirNode>) -> DirNode {
        let total = own + children.iter().map(|c| c.total_bytes).sum::<u64>();
        DirNode {
            name: name.into(),
            own_bytes: own,
            total_bytes: total,
            children,
            ..DirNode::default()
        }
    }

    #[test]
    fn attribution_names_folder_fix_writer_and_deleted_gap() {
        let journal = node("journal", 3 << 30, vec![]);
        let log = node("log", 0, vec![journal]);
        let var = node("var", 0, vec![log]);
        let t = tree("/", node("/", 0, vec![var]));
        let ch = vec![Change {
            path: "/var/log/journal".into(),
            before: 1 << 30,
            after: 3 << 30,
        }];
        let a = attribution_alert(
            "h",
            "/",
            Reason::Alert(Severity::Critical),
            &t,
            &ch,
            Some(20 << 30),
            "docker:app 12 MiB/s",
        )
        .unwrap();
        assert_eq!(a.severity, Severity::Critical);
        assert!(a.title.contains("/var/log/journal (+2 GiB)"), "{}", a.title);
        assert!(a.body.contains("journalctl --vacuum-size=1G"));
        assert!(a.body.contains("writing now: docker:app"));
        assert!(
            a.body.contains("held by deleted files still open")
                || a.body.contains("not found in any file"),
            "{}",
            a.body
        );
        // A quiet baseline walk with nothing growing sends nothing.
        assert!(
            attribution_alert("h", "/", Reason::Baseline, &t, &[], Some(3 << 30), "").is_none()
        );
    }

    #[test]
    fn per_user_caches_when_home_is_its_own_filesystem() {
        let cache = node(".cache", 9 << 20, vec![]);
        let bob = node("bob", 0, vec![cache]);
        let t = tree("/home", node("/home", 0, vec![bob]));
        let found = catalog_sizes(&t);
        assert!(
            found
                .iter()
                .any(|(_, p, b)| p == "/home/bob/.cache" && *b == 9 << 20),
            "{:?}",
            found.iter().map(|(_, p, _)| p).collect::<Vec<_>>()
        );
    }

    #[test]
    fn catalog_sizes_finds_known_locations() {
        let cache = node(".cache", 5 << 20, vec![]);
        let ann = node("ann", 0, vec![cache]);
        let home = node("home", 0, vec![ann]);
        let apt = node("apt", 7 << 20, vec![]);
        let vcache = node("cache", 0, vec![apt]);
        let var = node("var", 0, vec![vcache]);
        let t = tree("/", node("/", 0, vec![home, var]));
        let s = catalog_sizes(&t);
        assert_eq!(s[0].1, "/var/cache/apt");
        assert_eq!(s[1].1, "/home/ann/.cache");
    }

    #[test]
    fn scheduler_walks_at_startup_then_on_alert_and_respects_the_gap() {
        let d = std::env::temp_dir().join(format!("dux-sched-{}", std::process::id()));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/f"), vec![1u8; 300_000]).unwrap();
        let m = d.to_string_lossy().into_owned();
        let mut s = WalkScheduler::new(3600, 600, 1 << 30, 2, None);
        s.poll(0, &[(m.clone(), 0)]);
        assert!(s.running());
        let mut got = None;
        for _ in 0..200 {
            if let Some(x) = s.collect(1) {
                got = Some(x);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (_, reason, t, ch) = got.expect("walk finished");
        assert_eq!(reason, Reason::Startup);
        assert!(t.root.total_bytes >= 300_000 && ch.is_empty());
        // An alert inside the gap waits; after the gap it triggers a walk.
        s.note_alert(&m, Severity::Critical);
        s.poll(100, &[(m.clone(), 0)]);
        assert!(!s.running());
        s.poll(700, &[(m.clone(), 0)]);
        assert!(s.running());
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn collect_one(s: &mut WalkScheduler, now: i64) -> (String, Reason, Arc<Tree>, Vec<Change>) {
        for _ in 0..500 {
            if let Some(x) = s.collect(now) {
                return x;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("walk did not finish");
    }

    #[test]
    fn the_walk_thread_saves_the_snapshot_and_a_restart_loads_it_in_the_background() {
        let d = std::env::temp_dir().join(format!("dux-sched-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let snaps = d.join("snaps");
        std::fs::create_dir_all(d.join("data/sub")).unwrap();
        std::fs::write(d.join("data/sub/f"), vec![1u8; 300_000]).unwrap();
        let m = d.join("data").to_string_lossy().into_owned();
        let mut s = WalkScheduler::new(3600, 600, 1 << 30, 1, Some(snaps.clone()));
        s.poll(0, &[(m.clone(), 0)]);
        collect_one(&mut s, 1);
        assert!(
            crate::snapshot::file_for(&snaps, &m).is_file(),
            "saved by the walk thread"
        );
        assert!(snaps.join("history.jsonl").is_file());
        // A new scheduler (a restart) takes the saved one as its baseline.
        let mut r = WalkScheduler::new(3600, 600, 1 << 30, 1, Some(snaps.clone()));
        r.load_snapshots_async(&[m.clone(), "/not/a/mount".into()]);
        for _ in 0..200 {
            r.take_loaded();
            if r.known(&m) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(r.known(&m));
        r.poll(10, &[(m.clone(), 0)]);
        let (_, reason, _, changes) = collect_one(&mut r, 11);
        assert_eq!(reason, Reason::Startup);
        assert!(changes.is_empty(), "nothing grew");
        // A mount that is gone is forgotten.
        r.note_alert(&m, Severity::Warning);
        r.forget(&m);
        assert!(!r.known(&m));
        // Without a snapshot folder there is nothing to load.
        let mut n = WalkScheduler::new(3600, 600, 1 << 30, 1, None);
        n.load_snapshots_async(std::slice::from_ref(&m));
        assert!(n.loaded.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_walk_is_reported_and_the_scheduler_goes_on() {
        let mut s = WalkScheduler::new(3600, 600, 1 << 30, 1, None);
        let gone = "/definitely/not/here/dux".to_string();
        s.poll(0, &[(gone.clone(), 0)]);
        for _ in 0..200 {
            if !s.running() {
                break;
            }
            assert!(s.collect(1).is_none());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!s.running());
    }
}
