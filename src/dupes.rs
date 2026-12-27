//! `dux dupes`: files with the same content, and Docker images under
//! several tags.
//!
//! Files of `min_size` (1 MiB) or more are found with one fast walk (one
//! filesystem, never /proc, /sys, /dev, /run or Docker's data roots), then
//! narrowed in three steps so most files are never read in full:
//! 1. same size,
//! 2. same first and last 64 KiB,
//! 3. same SHA-256 of the whole content.
//!
//! Hard links to one inode are one file, never duplicates of each other.
//!
//! With Docker, each volume (`/var/lib/docker/volumes/<name>/_data`) and
//! each container's writable layer (its overlay UpperDir) is searched as a
//! place of its own, named by volume or container. They are never offered
//! for removal: change them from inside the container. Images that are one
//! image under several tags are listed too; removing an extra tag is
//! `docker image rm <repo:tag>` (untag only, never forced).
//!
//! Reading is bounded: a few reader threads (idle I/O class, lowest CPU
//! priority), one 1 MiB buffer each, files opened without following
//! symlinks and without updating their access time.
//!
//! Removing copies is RISKY and only ever done for copies the user picked.
//! Each removal is an `Action::RemoveDuplicate` applied by
//! `cleanup::apply` (never-touch, kill switch, audit log): at that moment
//! the copy must still be the file that was compared (device, inode, size,
//! mtime, one link, not open) and another copy must still exist with the
//! same SHA-256 (it is read again), so the last copy is never removed.

use crate::cleanup::{Action, Item, PlannedFile, Provenance};
use crate::util::{human, CommandExt};
use crate::walker::{FileView, FoundFile, WalkOptions};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

/// Smallest file compared by default.
pub const MIN_SIZE: u64 = 1 << 20;
/// Bytes read from each end of a file for the quick comparison.
const EDGE: u64 = 64 << 10;
/// Read buffer of each reader thread.
const BUF: usize = 1 << 20;
/// More candidate files than this are not collected (memory bound).
const MAX_FILES: usize = 2_000_000;
/// Never searched: kernel and runtime filesystems.
const SYSTEM_SKIP: &[&str] = &["/proc", "/sys", "/dev", "/run"];
/// Container data roots: searched only as named volumes and layers.
const CONTAINER_DATA: &[&str] = &[
    "/var/lib/docker",
    "/var/lib/containerd",
    "/var/lib/containers",
];

// ------------------------------------------------------------------ model

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceKind {
    Host,
    Volume,
    Layer,
}

/// A folder searched for duplicates, and how its files are named.
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub root: String,
    /// "" for the host, "volume pgdata", "container web".
    pub label: String,
    pub kind: PlaceKind,
}

/// One copy of a duplicated file.
#[derive(Clone, Debug, PartialEq)]
pub struct Copy {
    pub path: String,
    pub place: PlaceKind,
    /// The path as shown: "volume pgdata:/dump.sql" for Docker places.
    pub shown: String,
    /// Allocated bytes on disk.
    pub bytes: u64,
    pub size: u64,
    pub mtime: i64,
    pub uid: u32,
    pub owner: String,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    /// Why this copy is kept and never offered for removal.
    pub kept: Option<String>,
}

impl Copy {
    pub fn removable(&self) -> bool {
        self.kept.is_none()
    }
}

/// Files with the same content, newest copy first.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    /// SHA-256 of the content, hex.
    pub hash: String,
    pub size: u64,
    pub copies: Vec<Copy>,
}

impl Group {
    /// Disk space the extra copies take: all of them but the biggest one.
    pub fn wasted(&self) -> u64 {
        let total: u64 = self.copies.iter().map(|c| c.bytes).sum();
        total - self.copies.iter().map(|c| c.bytes).max().unwrap_or(0)
    }

    /// What removing every removable copy but one could free.
    pub fn removable(&self) -> u64 {
        let mut r: Vec<u64> = self
            .copies
            .iter()
            .filter(|c| c.removable())
            .map(|c| c.bytes)
            .collect();
        if r.len() == self.copies.len() {
            // Every copy could go: one must stay.
            r.sort_unstable();
            r.pop();
        }
        r.iter().sum()
    }

    /// The copy kept when the others go: the newest (or oldest) that is
    /// not in a container layer.
    pub fn keeper(&self, newest: bool) -> Option<usize> {
        let ok = |c: &&Copy| c.place != PlaceKind::Layer;
        let it = self.copies.iter().enumerate().filter(|(_, c)| ok(c));
        if newest {
            it.max_by_key(|(i, c)| (c.mtime, std::cmp::Reverse(*i)))
                .map(|(i, _)| i)
        } else {
            it.min_by_key(|(i, c)| (c.mtime, *i)).map(|(i, _)| i)
        }
    }

    /// Every removable copy but the keeper.
    pub fn all_but(&self, newest: bool) -> Vec<usize> {
        let Some(k) = self.keeper(newest) else {
            return Vec::new();
        };
        (0..self.copies.len())
            .filter(|&i| i != k && self.copies[i].removable())
            .collect()
    }
}

/// One image under several tags (same image ID).
#[derive(Clone, Debug, PartialEq)]
pub struct ImageDup {
    pub runtime: &'static str,
    pub id: String,
    pub size: u64,
    pub containers: u32,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub root: String,
    pub min_size: u64,
    /// Biggest waste first.
    pub groups: Vec<Group>,
    pub images: Vec<ImageDup>,
    /// Dangling images: (count, bytes only they use).
    pub dangling: (usize, u64),
    pub places: Vec<Place>,
    /// Files of min_size or more seen, and how many were read.
    pub files: u64,
    pub compared: u64,
    pub read_bytes: u64,
    pub seconds: f64,
    /// Things that did not stop the search (Docker missing, a place unreadable).
    pub notes: Vec<String>,
    pub stopped: bool,
    /// Docker's data root, where untagging is scoped.
    pub docker_root: String,
}

impl Report {
    pub fn wasted(&self) -> u64 {
        self.groups.iter().map(Group::wasted).sum()
    }
    pub fn removable(&self) -> u64 {
        self.groups.iter().map(Group::removable).sum()
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub root: String,
    pub min_size: u64,
    /// Search Docker volumes and container layers, and list image tags.
    pub docker: bool,
    /// Walk threads.
    pub threads: usize,
    /// Files read at the same time.
    pub readers: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            root: "/".into(),
            min_size: MIN_SIZE,
            docker: true,
            threads: 4,
            readers: 2,
        }
    }
}

/// Live progress of a search, shared with the screen showing it.
#[derive(Default)]
pub struct Progress {
    /// 0 walking, 1 Docker, 2 comparing, 3 done.
    pub phase: AtomicU8,
    pub walked: Arc<AtomicU64>,
    pub to_read: AtomicU64,
    pub read: AtomicU64,
    pub bytes_to_read: AtomicU64,
    pub bytes_read: AtomicU64,
    pub cancel: AtomicBool,
}

impl Progress {
    pub fn text(&self) -> String {
        match self.phase.load(Ordering::Relaxed) {
            0 => format!("walking · {} entries", self.walked.load(Ordering::Relaxed)),
            1 => "asking Docker for volumes and containers".into(),
            2 => format!(
                "comparing · {} of {} files · {} of {} read",
                self.read.load(Ordering::Relaxed),
                self.to_read.load(Ordering::Relaxed),
                human(self.bytes_read.load(Ordering::Relaxed) as i64),
                human(self.bytes_to_read.load(Ordering::Relaxed) as i64)
            ),
            _ => "done".into(),
        }
    }
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

// ----------------------------------------------------------------- search

/// Search `o.root` (and Docker's places when `o.docker`).
pub fn search(o: &Options, p: &Progress) -> Report {
    let t = std::time::Instant::now();
    let root = crate::walker::canonical_root(&o.root);
    let mut places = vec![Place {
        root: root.clone(),
        label: String::new(),
        kind: PlaceKind::Host,
    }];
    let mut notes = Vec::new();
    let mut images = Vec::new();
    let mut dangling = (0, 0);
    let mut docker_root = String::new();
    if o.docker {
        p.phase.store(1, Ordering::Relaxed);
        match crate::docker::collect() {
            Ok(r) => {
                places.extend(docker_places(&r, |rt, id| {
                    crate::docker::upper_dir(rt, id).ok()
                }));
                (images, dangling) = image_dups(&r);
                docker_root = r.root_dir.clone();
            }
            Err(e) => notes.push(format!("Docker not searched: {e:#}")),
        }
    }
    let mut r = scan(&places, o, p);
    r.root = root;
    r.images = images;
    r.dangling = dangling;
    r.docker_root = docker_root;
    r.notes.splice(0..0, notes);
    r.seconds = t.elapsed().as_secs_f64();
    r
}

/// Docker's searchable places: every local volume's data folder and every
/// container's writable layer, named.
pub fn docker_places(
    r: &crate::docker::Report,
    upper: impl Fn(&str, &str) -> Option<String>,
) -> Vec<Place> {
    let mut out = Vec::new();
    let root = if r.root_dir.is_empty() {
        "/var/lib/docker"
    } else {
        r.root_dir.trim_end_matches('/')
    };
    for v in &r.volumes {
        if !(v.driver.is_empty() || v.driver == "local") {
            continue;
        }
        let dir = if v.mountpoint.is_empty() {
            format!("{root}/volumes/{}/_data", v.name)
        } else {
            v.mountpoint.clone()
        };
        if Path::new(&dir).is_dir() {
            out.push(Place {
                root: dir,
                label: format!("volume {}", short_name(&v.name)),
                kind: PlaceKind::Volume,
            });
        }
    }
    for c in &r.containers {
        if let Some(dir) = upper(c.runtime, &c.id).filter(|d| Path::new(d).is_dir()) {
            out.push(Place {
                root: dir,
                label: format!("container {}", c.name),
                kind: PlaceKind::Layer,
            });
        }
    }
    out
}

/// Anonymous volume names are 64 hex characters: show 12.
fn short_name(n: &str) -> &str {
    if n.len() == 64 && n.bytes().all(|b| b.is_ascii_hexdigit()) {
        &n[..12]
    } else {
        n
    }
}

/// Images under several tags, and the dangling ones.
pub fn image_dups(r: &crate::docker::Report) -> (Vec<ImageDup>, (usize, u64)) {
    let mut by_id: Vec<ImageDup> = Vec::new();
    let mut dangling = (0usize, 0u64);
    for i in &r.images {
        let tagged = !i.name.starts_with("<none>") && !i.name.ends_with(":<none>");
        if i.dangling || !tagged {
            if i.dangling {
                dangling.0 += 1;
                dangling.1 += i.unique;
            }
            continue;
        }
        let id = i.id.trim_start_matches("sha256:");
        if id.is_empty() {
            continue;
        }
        match by_id
            .iter_mut()
            .find(|d| d.runtime == i.runtime && d.id == id)
        {
            Some(d) => {
                if !d.tags.contains(&i.name) {
                    d.tags.push(i.name.clone());
                }
                d.containers = d.containers.max(i.containers);
            }
            None => by_id.push(ImageDup {
                runtime: i.runtime,
                id: id.to_string(),
                size: i.size,
                containers: i.containers,
                tags: vec![i.name.clone()],
            }),
        }
    }
    by_id.retain(|d| d.tags.len() > 1);
    for d in &mut by_id {
        d.tags.sort();
    }
    by_id.sort_by_key(|d| std::cmp::Reverse(d.size));
    (by_id, dangling)
}

fn under(path: &[u8], dir: &str) -> bool {
    let d = dir.trim_end_matches('/').as_bytes();
    path.starts_with(d) && (path.len() == d.len() || path.get(d.len()) == Some(&b'/'))
}

/// A candidate file and the place it was found in.
struct Cand {
    f: FoundFile,
    place: usize,
    nlink: u64,
}

/// Walk the places, then compare what could be the same.
pub fn scan(places: &[Place], o: &Options, p: &Progress) -> Report {
    let mut r = Report {
        min_size: o.min_size,
        places: places.to_vec(),
        ..Report::default()
    };
    p.phase.store(0, Ordering::Relaxed);
    let mut cands: Vec<Cand> = Vec::new();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let docker_roots: Vec<&str> = places
        .iter()
        .filter(|pl| pl.kind != PlaceKind::Host)
        .map(|pl| pl.root.as_str())
        .collect();
    for (pi, place) in places.iter().enumerate() {
        if p.stopped() {
            r.stopped = true;
            return r;
        }
        let host = place.kind == PlaceKind::Host;
        // The host walk never enters the system or container data roots.
        let skip: Vec<Vec<u8>> = if host {
            SYSTEM_SKIP
                .iter()
                .chain(CONTAINER_DATA)
                .copied()
                .chain(docker_roots.iter().copied())
                .filter(|d| *d != place.root)
                .map(|d| d.as_bytes().to_vec())
                .collect()
        } else {
            Vec::new()
        };
        let min = o.min_size.max(1);
        let skip_f = skip.clone();
        let opts = WalkOptions {
            filter: Some(Box::new(move |f: &FileView| {
                f.mode & libc::S_IFMT == libc::S_IFREG
                    && f.apparent >= min
                    && !skip_f.iter().any(|s| {
                        f.dir.starts_with(s)
                            && (f.dir.len() == s.len() || f.dir.get(s.len()) == Some(&b'/'))
                    })
            })),
            max_found: MAX_FILES.saturating_sub(cands.len()),
            progress: Some(p.walked.clone()),
            skip_dirs: skip,
        };
        match crate::walker::walk_with(&place.root, o.threads, opts) {
            Ok((t, found)) => {
                if found.len() >= MAX_FILES.saturating_sub(cands.len()) {
                    r.notes.push(format!(
                        "more than {MAX_FILES} files of {} or more; the rest were not compared",
                        human(o.min_size as i64)
                    ));
                }
                if t.stats.errors > 0 && host {
                    r.notes.push(format!(
                        "{} entries under {} could not be read",
                        t.stats.errors, place.root
                    ));
                }
                for f in found {
                    // A hard link is the same file, never a duplicate.
                    if seen.insert((f.dev, f.ino)) {
                        cands.push(Cand {
                            f,
                            place: pi,
                            nlink: 1,
                        });
                    }
                }
            }
            Err(e) => r.notes.push(format!(
                "{} not searched: {e:#}",
                if host {
                    place.root.clone()
                } else {
                    place.label.clone()
                }
            )),
        }
    }
    r.files = cands.len() as u64;
    // 1. Same size.
    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, c) in cands.iter().enumerate() {
        by_size.entry(c.f.apparent).or_default().push(i);
    }
    let sized: Vec<Vec<usize>> = by_size.into_values().filter(|v| v.len() > 1).collect();
    p.phase.store(2, Ordering::Relaxed);
    let pool = reader_pool(o.readers);
    // 2. Same first and last 64 KiB.
    let quick: Vec<usize> = sized.iter().flatten().copied().collect();
    p.to_read.store(quick.len() as u64, Ordering::Relaxed);
    p.bytes_to_read.store(
        quick
            .iter()
            .map(|&i| cands[i].f.apparent.min(2 * EDGE))
            .sum(),
        Ordering::Relaxed,
    );
    let edges = read_all(&pool, &cands, &quick, p, |c, p| edge_hash(&c.f, p));
    if p.stopped() {
        r.stopped = true;
        return r;
    }
    let mut by_edge: HashMap<(u64, [u8; 32]), Vec<usize>> = HashMap::new();
    for (i, h) in quick.iter().zip(edges) {
        if let Some((h, _)) = h {
            by_edge
                .entry((cands[*i].f.apparent, h))
                .or_default()
                .push(*i);
        }
    }
    // 3. Same SHA-256 of everything.
    let full: Vec<usize> = by_edge
        .into_values()
        .filter(|v| v.len() > 1)
        .flatten()
        .collect();
    p.read.store(0, Ordering::Relaxed);
    p.bytes_read.store(0, Ordering::Relaxed);
    p.to_read.store(full.len() as u64, Ordering::Relaxed);
    p.bytes_to_read.store(
        full.iter().map(|&i| cands[i].f.apparent).sum(),
        Ordering::Relaxed,
    );
    let hashes = read_all(&pool, &cands, &full, p, |c, p| content_hash(&c.f, Some(p)));
    if p.stopped() {
        r.stopped = true;
        return r;
    }
    r.compared = full.len() as u64;
    r.read_bytes = p.bytes_read.load(Ordering::Relaxed);
    let mut by_hash: HashMap<(u64, [u8; 32]), Vec<usize>> = HashMap::new();
    for (i, h) in full.iter().zip(hashes) {
        if let Some((h, nlink)) = h {
            cands[*i].nlink = nlink;
            by_hash
                .entry((cands[*i].f.apparent, h))
                .or_default()
                .push(*i);
        }
    }
    let users = crate::insight::users();
    let open = crate::cleanup::open_now();
    let never = crate::protect::load();
    let mut groups: Vec<Group> = by_hash
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|((size, h), v)| {
            let mut copies: Vec<Copy> = v
                .into_iter()
                .map(|i| {
                    let c = &cands[i];
                    let pl = &places[c.place];
                    let shown = match pl.kind {
                        PlaceKind::Host => c.f.path.clone(),
                        _ => format!(
                            "{}:{}",
                            pl.label,
                            c.f.path
                                .strip_prefix(pl.root.trim_end_matches('/'))
                                .unwrap_or(&c.f.path)
                        ),
                    };
                    let mut copy = Copy {
                        path: c.f.path.clone(),
                        place: pl.kind,
                        shown,
                        bytes: c.f.bytes,
                        size,
                        mtime: c.f.mtime,
                        uid: c.f.uid,
                        owner: users
                            .get(&c.f.uid)
                            .cloned()
                            .unwrap_or_else(|| c.f.uid.to_string()),
                        dev: c.f.dev,
                        ino: c.f.ino,
                        nlink: c.nlink,
                        kept: None,
                    };
                    copy.kept = kept_reason(&copy, &open, &never);
                    copy
                })
                .collect();
            copies.sort_by(|a, b| b.mtime.cmp(&a.mtime).then(a.path.cmp(&b.path)));
            Group {
                hash: hex(&h),
                size,
                copies,
            }
        })
        .collect();
    // Package files: one ownership query for every copy still removable.
    let ask: Vec<String> = groups
        .iter()
        .flat_map(|g| g.copies.iter())
        .filter(|c| c.removable())
        .map(|c| c.path.clone())
        .collect();
    let owned = package_owned(&ask);
    for c in groups.iter_mut().flat_map(|g| g.copies.iter_mut()) {
        if c.removable() && owned.contains(&c.path) {
            c.kept = Some("package file".into());
        }
    }
    groups.sort_by(|a, b| {
        b.wasted()
            .cmp(&a.wasted())
            .then(a.copies[0].path.cmp(&b.copies[0].path))
    });
    r.groups = groups;
    p.phase.store(3, Ordering::Relaxed);
    r
}

/// Why a copy is never offered for removal, if it is not.
fn kept_reason(c: &Copy, open: &HashSet<(u64, u64)>, never: &[String]) -> Option<String> {
    let p = c.path.as_str();
    Some(
        match () {
            _ if c.place == PlaceKind::Layer => "container layer (read-only)",
            _ if c.place == PlaceKind::Volume => "Docker volume",
            _ if crate::cleanup::system_path(p)
                || CONTAINER_DATA.iter().any(|d| under(p.as_bytes(), d)) =>
            {
                "system folder"
            }
            _ if crate::catalog::never(p) => "database, swap or app state",
            _ if crate::protect::covered(never, p) => "never-touch",
            _ if open.contains(&(c.dev, c.ino)) => "open by a process",
            _ if c.nlink > 1 => "has other hard links",
            _ => return None,
        }
        .to_string(),
    )
}

fn reader_pool(n: usize) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(n.clamp(1, 8))
        .thread_name(|i| format!("dux-dupes-{i}"))
        .start_handler(|_| {
            // SAFETY: setpriority/ioprio_set on the calling thread: lowest
            // CPU priority and the idle I/O class, so services come first.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
            }
        })
        .build()
        .unwrap_or_else(|_| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .expect("one reader thread")
        })
}

/// Read the files `idx` points at on the reader pool; None for a file
/// that vanished, changed or could not be read.
fn read_all(
    pool: &rayon::ThreadPool,
    cands: &[Cand],
    idx: &[usize],
    p: &Progress,
    f: impl Fn(&Cand, &Progress) -> std::io::Result<([u8; 32], u64)> + Sync,
) -> Vec<Option<([u8; 32], u64)>> {
    use rayon::prelude::*;
    pool.install(|| {
        idx.par_iter()
            .map(|&i| {
                if p.stopped() {
                    return None;
                }
                let r = f(&cands[i], p).ok();
                p.read.fetch_add(1, Ordering::Relaxed);
                r
            })
            .collect()
    })
}

// ---------------------------------------------------------------- reading

/// Open a file for reading: no symlink followed, no access time written,
/// never blocking on a special file.
fn open_ro(path: &str) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let base = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(base | libc::O_NOATIME)
        .open(path)
    {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(base)
            .open(path),
        r => r,
    }
}

/// Is the open file still the one the walk saw (same inode and size)?
fn same_file(m: &std::fs::Metadata, f: &FoundFile) -> bool {
    m.is_file() && m.dev() == f.dev && m.ino() == f.ino && m.size() == f.apparent
}

fn changed(path: &str) -> std::io::Error {
    std::io::Error::other(format!("{path} changed while it was compared"))
}

/// SHA-256 of the size and the first and last 64 KiB (all of a small file).
fn edge_hash(f: &FoundFile, p: &Progress) -> std::io::Result<([u8; 32], u64)> {
    use std::os::unix::fs::FileExt;
    let file = open_ro(&f.path)?;
    let m = file.metadata()?;
    if !same_file(&m, f) {
        return Err(changed(&f.path));
    }
    let spans = if f.apparent <= 2 * EDGE {
        vec![(0, f.apparent)]
    } else {
        vec![(0, EDGE), (f.apparent - EDGE, EDGE)]
    };
    let mut h = Sha256::new();
    h.update(f.apparent.to_le_bytes());
    let mut buf = vec![0u8; (2 * EDGE) as usize];
    for (off, len) in spans {
        let b = &mut buf[..len as usize];
        file.read_exact_at(b, off).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                changed(&f.path)
            } else {
                e
            }
        })?;
        h.update(&*b);
        p.bytes_read.fetch_add(len, Ordering::Relaxed);
    }
    Ok((h.finalize().into(), m.nlink()))
}

/// SHA-256 of the whole content of the file the walk saw. Errors when it
/// is no longer that file or changed while being read. Returns the hash
/// and the file's link count.
fn content_hash(f: &FoundFile, p: Option<&Progress>) -> std::io::Result<([u8; 32], u64)> {
    use std::io::Read;
    let mut file = open_ro(&f.path)?;
    let before = file.metadata()?;
    if !same_file(&before, f) {
        return Err(changed(&f.path));
    }
    let mut h = Sha256::new();
    let mut buf = vec![0u8; BUF];
    loop {
        if p.is_some_and(Progress::stopped) {
            return Err(std::io::Error::other("stopped"));
        }
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
        if let Some(p) = p {
            p.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
    let after = file.metadata()?;
    if after.size() != before.size()
        || after.mtime() != before.mtime()
        || after.mtime_nsec() != before.mtime_nsec()
    {
        return Err(changed(&f.path));
    }
    Ok((h.finalize().into(), after.nlink()))
}

fn hex(h: &[u8]) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

// ------------------------------------------------------ package ownership

/// Which of `paths` a package installed (dpkg or rpm). A path that cannot
/// be checked counts as owned: it is then kept, never offered.
pub fn package_owned(paths: &[String]) -> HashSet<String> {
    if paths.is_empty() {
        return HashSet::new();
    }
    if Path::new("/var/lib/dpkg/info").is_dir() {
        return dpkg_owned(paths);
    }
    if crate::util::which("rpm").is_some() {
        return paths
            .iter()
            .filter(|p| {
                crate::util::command("rpm")
                    .args(["-qf", "--", p.as_str()])
                    .capped_output(std::time::Duration::from_secs(30), 1 << 20)
                    .map_or(true, |o| o.status.code() != Some(1))
            })
            .cloned()
            .collect();
    }
    HashSet::new()
}

/// dpkg-query -S matches an absolute path without wildcards exactly;
/// paths with wildcard characters cannot be asked and count as owned.
fn dpkg_owned(paths: &[String]) -> HashSet<String> {
    let glob = |p: &str| p.contains(['*', '?', '[', ']', '\\']);
    let mut owned: HashSet<String> = paths.iter().filter(|p| glob(p)).cloned().collect();
    let ask: Vec<&String> = paths.iter().filter(|p| !glob(p)).collect();
    for chunk in ask.chunks(200) {
        let out = crate::util::command("dpkg-query")
            .arg("-S")
            .args(chunk.iter().map(|s| s.as_str()))
            .capped_output(std::time::Duration::from_secs(60), 16 << 20);
        match out {
            // 0: all found, 1: some not found. Anything else: unknown.
            Ok(o) if matches!(o.status.code(), Some(0 | 1)) => {
                let found = parse_dpkg_search(&String::from_utf8_lossy(&o.stdout));
                owned.extend(
                    chunk
                        .iter()
                        .filter(|p| found.contains(p.as_str()))
                        .map(|p| (*p).clone()),
                );
            }
            _ => owned.extend(chunk.iter().map(|p| (*p).clone())),
        }
    }
    owned
}

/// The paths named in `dpkg-query -S` output ("pkg1, pkg2: /path", and
/// "diversion by pkg from: /path").
fn parse_dpkg_search(out: &str) -> HashSet<String> {
    out.lines()
        .filter_map(|l| l.split_once(": ").map(|(_, p)| p.trim().to_string()))
        .filter(|p| p.starts_with('/'))
        .collect()
}

// ---------------------------------------------------------------- removal

/// What `Action::RemoveDuplicate` removes, with what it was planned against.
#[derive(Clone, Debug, PartialEq)]
pub enum Removal {
    /// One copy of a file; `keep` must still hold the same content.
    File {
        file: PlannedFile,
        keep: PathBuf,
        /// SHA-256 of the group's content, hex.
        hash: String,
    },
    /// One tag of an image that has other tags (untag only).
    Tag {
        runtime: String,
        tag: String,
        id: String,
    },
}

/// The removal items for the picked copies of one group. Refused when a
/// picked copy is kept, or nothing would remain outside container layers.
pub fn removal_items(g: &Group, picked: &[usize]) -> Result<Vec<Item>, String> {
    let keep = (0..g.copies.len())
        .filter(|i| !picked.contains(i))
        .filter(|&i| g.copies[i].place != PlaceKind::Layer)
        .max_by_key(|&i| (g.copies[i].place == PlaceKind::Host, g.copies[i].mtime))
        .ok_or_else(|| {
            "At least one copy must stay (outside a container layer); nothing removed.".to_string()
        })?;
    let mut out = Vec::new();
    for &i in picked {
        let c = g.copies.get(i).ok_or("no such copy")?;
        if let Some(why) = &c.kept {
            return Err(format!("{} is kept ({why}).", c.shown));
        }
        out.push(file_item(g, c, &g.copies[keep]));
    }
    Ok(out)
}

fn file_item(g: &Group, c: &Copy, keep: &Copy) -> Item {
    Item {
        level: 4,
        what: format!("duplicate {} (a copy stays: {})", c.path, keep.shown),
        action: Action::RemoveDuplicate {
            path: PathBuf::from(&c.path),
            dup: Box::new(Removal::File {
                file: PlannedFile {
                    path: PathBuf::from(&c.path),
                    dev: c.dev,
                    ino: c.ino,
                    mtime: c.mtime,
                    size: c.size,
                    single_link: true,
                },
                keep: PathBuf::from(&keep.path),
                hash: g.hash.clone(),
            }),
        },
        frees: c.bytes,
        provenance: Provenance::Duplicates,
    }
}

/// Untag `tag` of an image that keeps other tags.
pub fn untag_item(d: &ImageDup, tag: &str, root: &str) -> Item {
    Item {
        level: 4,
        what: format!(
            "untag {tag} (image {} stays as {})",
            &d.id[..d.id.len().min(12)],
            d.tags
                .iter()
                .filter(|t| *t != tag)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ),
        action: Action::RemoveDuplicate {
            path: PathBuf::from(if root.is_empty() {
                "/var/lib/docker"
            } else {
                root
            }),
            dup: Box::new(Removal::Tag {
                runtime: crate::docker::program(d.runtime).to_string(),
                tag: tag.to_string(),
                id: d.id.clone(),
            }),
        },
        frees: 0,
        provenance: Provenance::Duplicates,
    }
}

/// The checks made at the moment of a removal, after `cleanup::apply`'s
/// never-touch and kill-switch checks; the file's own identity (device,
/// inode, size, mtime, one link, not open) is checked again by the
/// removal itself, right before the unlink.
pub fn verify(path: &Path, d: &Removal) -> Result<()> {
    match d {
        Removal::File { file, keep, hash } => {
            anyhow::ensure!(file.path == path, "plan mismatch for {}", path.display());
            let p = path.to_string_lossy();
            crate::refuse_unless!(
                path.is_absolute()
                    && !crate::cleanup::system_path(&p)
                    && !CONTAINER_DATA.iter().any(|d| under(p.as_bytes(), d)),
                "{p} is in a system or container folder; not removed"
            );
            crate::refuse_unless!(
                !crate::catalog::never(&p),
                "{p} is never deleted by dux (database, swap or app state)"
            );
            crate::refuse_unless!(
                !package_owned(&[p.to_string()]).contains(p.as_ref()),
                "{p} belongs to an installed package; not removed"
            );
            let k = keep.to_string_lossy().into_owned();
            let m = std::fs::symlink_metadata(keep).map_err(|e| {
                refused(format!(
                    "the copy that stays, {k}, is gone ({e}); {p} not removed"
                ))
            })?;
            crate::refuse_unless!(
                m.file_type().is_file(),
                "the copy that stays, {k}, is no longer a regular file; {p} not removed"
            );
            crate::refuse_unless!(
                !(m.dev() == file.dev && m.ino() == file.ino),
                "{k} is the same file as {p}; not removed"
            );
            crate::refuse_unless!(
                m.size() == file.size,
                "the copy that stays, {k}, changed size; {p} not removed"
            );
            let found = FoundFile {
                path: k.clone(),
                bytes: 0,
                apparent: m.size(),
                mtime: m.mtime(),
                uid: m.uid(),
                dev: m.dev(),
                ino: m.ino(),
            };
            let (h, _) = content_hash(&found, None).map_err(|e| {
                refused(format!(
                    "cannot read the copy that stays, {k} ({e}); {p} not removed"
                ))
            })?;
            crate::refuse_unless!(
                hex(&h) == *hash,
                "the copy that stays, {k}, no longer has the same content; {p} not removed"
            );
            Ok(())
        }
        Removal::Tag { runtime, tag, id } => {
            let (now, tags) = image_tags(runtime, tag)?;
            crate::refuse_unless!(
                now.trim_start_matches("sha256:") == id.trim_start_matches("sha256:"),
                "{tag} now names another image; not untagged"
            );
            crate::refuse_unless!(
                tags.iter().any(|t| t != tag),
                "{tag} is the image's last tag; not untagged"
            );
            Ok(())
        }
    }
}

fn refused(s: String) -> anyhow::Error {
    anyhow::Error::new(crate::util::Refused(s))
}

/// The image a tag names now, and all of that image's tags.
fn image_tags(runtime: &str, tag: &str) -> Result<(String, Vec<String>)> {
    let out = crate::util::command(runtime)
        .args([
            "image",
            "inspect",
            "--format",
            "{{.Id}} {{json .RepoTags}}",
            "--",
            tag,
        ])
        .capped_output(std::time::Duration::from_secs(60), 4 << 20)
        .with_context(|| format!("running {runtime} image inspect"))?;
    anyhow::ensure!(
        out.status.success(),
        "{runtime} image inspect {tag}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    parse_image_tags(&String::from_utf8_lossy(&out.stdout))
        .with_context(|| format!("unexpected {runtime} image inspect output"))
}

fn parse_image_tags(s: &str) -> Option<(String, Vec<String>)> {
    let (id, json) = s.trim().split_once(' ')?;
    let tags: Vec<String> = serde_json::from_str(json.trim()).ok()?;
    Some((id.to_string(), tags))
}

/// Remove a tag (never forced: Docker refuses when it would delete an
/// image a container uses).
pub fn untag(d: &Removal) -> Result<()> {
    let Removal::Tag { runtime, tag, .. } = d else {
        anyhow::bail!("not a tag");
    };
    let out = crate::util::command(runtime)
        .args(["image", "rm", "--", tag])
        .capped_output(std::time::Duration::from_secs(120), 4 << 20)
        .with_context(|| format!("running {runtime}"))?;
    anyhow::ensure!(
        out.status.success(),
        "{runtime} image rm {tag}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

// -------------------------------------------------------------- output

pub fn to_json(r: &Report) -> serde_json::Value {
    use serde_json::json;
    json!({
        "root": r.root,
        "min_size": r.min_size,
        "wasted": r.wasted(),
        "removable": r.removable(),
        "files": r.files,
        "compared": r.compared,
        "read_bytes": r.read_bytes,
        "seconds": r.seconds,
        "stopped": r.stopped,
        "places": r.places.iter().filter(|p| p.kind != PlaceKind::Host).map(|p| json!({
            "label": p.label,
            "path": p.root,
        })).collect::<Vec<_>>(),
        "groups": r.groups.iter().map(|g| json!({
            "sha256": g.hash,
            "size": g.size,
            "copies": g.copies.len(),
            "wasted": g.wasted(),
            "removable": g.removable(),
            "files": g.copies.iter().map(|c| json!({
                "path": c.path,
                "shown": c.shown,
                "place": match c.place {
                    PlaceKind::Host => "host",
                    PlaceKind::Volume => "volume",
                    PlaceKind::Layer => "container",
                },
                "bytes": c.bytes,
                "mtime": c.mtime,
                "owner": c.owner,
                "uid": c.uid,
                "kept": c.kept,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "images": r.images.iter().map(|d| json!({
            "runtime": d.runtime,
            "id": d.id,
            "size": d.size,
            "containers": d.containers,
            "tags": d.tags,
        })).collect::<Vec<_>>(),
        "dangling": {"count": r.dangling.0, "bytes": r.dangling.1},
        "notes": r.notes,
    })
}

/// A date for a copy line: "2026-12-01 10:04" (UTC).
pub fn date(t: i64) -> String {
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        secs / 3600,
        secs % 3600 / 60
    )
}

/// "3 copies, 1.0 GiB each, 2.0 GiB wasted"
pub fn summary(g: &Group) -> String {
    format!(
        "{} copies, {} each, {} wasted",
        g.copies.len(),
        human(g.size as i64),
        human(g.wasted() as i64)
    )
}

/// The text report: groups by waste, the first 10 unless `details`
/// (which also lists every copy).
pub fn print(r: &Report, details: bool, width: usize) {
    let h = |b: u64| human(b as i64);
    println!(
        "{}: {} of duplicate files of {} or more, {} wasted ({} removable; {} files compared in {:.0} s)",
        r.root,
        match r.groups.len() {
            1 => "1 group".to_string(),
            n => format!("{n} groups"),
        },
        h(r.min_size),
        h(r.wasted()),
        h(r.removable()),
        r.compared,
        r.seconds
    );
    let show = if details { r.groups.len() } else { 10 };
    for g in r.groups.iter().take(show) {
        let head = format!("  {:<44}", summary(g));
        if details {
            println!("  {}", summary(g));
            for c in &g.copies {
                println!(
                    "      {}  {:<10} {}{}",
                    date(c.mtime),
                    crate::util::shorten_middle(&c.owner, 10),
                    c.shown,
                    c.kept
                        .as_ref()
                        .map(|k| format!("  [kept: {k}]"))
                        .unwrap_or_default()
                );
            }
        } else {
            let room = width.saturating_sub(head.chars().count() + 8).max(20);
            println!(
                "{head}  {} (+{})",
                crate::util::shorten_middle(&g.copies[0].shown, room),
                g.copies.len() - 1
            );
        }
    }
    if r.groups.len() > show {
        println!("  … {} more groups", r.groups.len() - show);
    }
    if !r.images.is_empty() {
        println!(
            "\nDocker images under several tags: {} (untagging frees no space; the image stays while one tag remains)",
            r.images.len()
        );
        for d in r.images.iter().take(if details { usize::MAX } else { 5 }) {
            println!(
                "  {:<12}  {:>10}  {}",
                &d.id[..d.id.len().min(12)],
                h(d.size),
                d.tags.join(", ")
            );
        }
    }
    if r.dangling.0 > 0 {
        println!(
            "\nDangling images: {}, {} (Cleanup removes them: docker image prune)",
            r.dangling.0,
            h(r.dangling.1)
        );
    }
    for n in &r.notes {
        println!("Note: {n}");
    }
    if r.stopped {
        println!("Stopped before the end; the list is incomplete.");
    }
}

/// The CLI fixes (RISKY, picked by number only): for each group, every
/// removable copy but the one that stays (a copy kept anyway, else the
/// newest); for each image, every tag but the first.
pub fn suggestions(r: &Report) -> Vec<crate::fix::Suggestion> {
    let mut out = Vec::new();
    for g in &r.groups {
        // A copy that is kept anyway stays; else the newest.
        let kept = (0..g.copies.len())
            .find(|&i| !g.copies[i].removable() && g.copies[i].place != PlaceKind::Layer);
        let Some(k) = kept.or_else(|| g.keeper(true)) else {
            continue;
        };
        for i in (0..g.copies.len()).filter(|&i| i != k && g.copies[i].removable()) {
            out.push(crate::fix::assess(file_item(g, &g.copies[i], &g.copies[k])));
        }
    }
    for d in &r.images {
        for t in d.tags.iter().skip(1) {
            out.push(crate::fix::assess(untag_item(d, t, &r.docker_root)));
        }
    }
    out
}

/// Live progress on stderr while comparing (the walker shows its own).
pub fn show_progress(p: Arc<Progress>) {
    use std::io::{IsTerminal, Write};
    if !std::io::stderr().is_terminal() {
        return;
    }
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(200));
        match p.phase.load(Ordering::Relaxed) {
            2 => {
                let _ = write!(std::io::stderr(), "\r\x1b[2K {}", p.text());
                let _ = std::io::stderr().flush();
            }
            3 => {
                let _ = write!(std::io::stderr(), "\r\x1b[2K");
                let _ = std::io::stderr().flush();
                return;
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests;
