//! `dux sentinel`: a tiny always-on disk monitor.
//!
//! Every few seconds it calls `statvfs` on each real mounted filesystem. That
//! is one syscall per mount, reads counters the kernel already keeps, and does
//! no disk I/O, so it is exact and never stale. From those numbers it raises:
//!
//! - space:    used % crosses the warning or critical threshold
//! - inodes:   inode use crosses the warning or critical threshold
//! - fill:     at the current growth rate the filesystem is full soon
//! - burst:    the filesystem grew by more than N bytes inside the window
//! - readonly: a filesystem that was writable became read-only
//!
//! Alerts are controlled so they cannot flood: a condition alerts when it
//! starts or gets worse, repeats only after a quiet interval, clears with
//! hysteresis, and a global hourly cap applies. `wall` (a message on every
//! logged-in terminal) is reserved for critical alerts, with its own minimum
//! gap per filesystem and an hourly cap.

use crate::notify::{self, Alert, NotifyConfig, Severity};
use anyhow::{Context, Result};
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::time::Duration;

/// Filesystem types never worth watching: kernel pseudo filesystems and
/// read-only images that are always 100% full by design.
const SKIP_FSTYPES: &[&str] = &[
    "proc",
    "sysfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "pstore",
    "bpf",
    "tracefs",
    "debugfs",
    "securityfs",
    "configfs",
    "fusectl",
    "mqueue",
    "hugetlbfs",
    "autofs",
    "binfmt_misc",
    "nsfs",
    "rpc_pipefs",
    "efivarfs",
    "squashfs",
    "iso9660",
    "udf",
    "overlay",
    "ramfs",
    "devtmpfs",
    "fuse.lxcfs",
    "fuse.portal",
    "fuse.gvfsd-fuse",
    "selinuxfs",
    "nfsd",
];

#[derive(Clone, Debug)]
pub struct Settings {
    pub interval: Duration,
    /// Check interval for a disk past its warning level.
    pub fast_interval: Duration,
    pub warn_pct: f64,
    pub crit_pct: f64,
    pub inode_warn_pct: f64,
    pub inode_crit_pct: f64,
    /// Percentage points below a threshold before a condition clears.
    pub hysteresis_pct: f64,
    pub fill_warn_hours: f64,
    pub fill_crit_hours: f64,
    /// Growth inside `window` that counts as a burst.
    pub burst_bytes: u64,
    pub window: Duration,
    /// Ignore growth-based alerts on filesystems smaller than this.
    pub min_fs_bytes: u64,
    pub warn_repeat: Duration,
    pub crit_repeat: Duration,
    /// Resend early when used % rises this many points above the last alert.
    pub worsen_pct: f64,
    /// Never resend an unchanged-level alert sooner than this.
    pub worsen_min_gap: Duration,
    /// A level steps down only after holding the lower level this long.
    pub ease_after: Duration,
    /// History needed before a full-in-hours warning (critical needs 1 min).
    pub fill_warn_history: Duration,
    /// History needed before a full-in-hours critical.
    pub fill_crit_history: Duration,
    pub wall_min_gap: Duration,
    pub wall_max_per_hour: usize,
    pub max_alerts_per_hour: usize,
    /// Only these mount points, if set.
    pub only_mounts: Vec<String>,
    /// Alert on projected time-to-full (off by default: noisy on build hosts).
    pub fill_alerts: bool,
    /// Alert on growth bursts (off by default).
    pub burst_alerts: bool,
    /// wall broadcasts only when a disk is at least this full (or out of inodes).
    pub wall_pct: f64,
    /// Walk local filesystems to say which folder is growing.
    pub walk: bool,
    pub walk_every: Duration,
    pub walk_min_gap: Duration,
    /// Growth since the last walk that triggers an early walk.
    pub walk_trigger_bytes: u64,
    pub walk_threads: usize,
    pub snapshot_dir: std::path::PathBuf,
    /// Automatic cleanup (spec 4.5): off unless enabled and approved.
    pub auto: crate::auto::Policy,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            interval: Duration::from_secs(60),
            fast_interval: Duration::from_secs(5),
            warn_pct: 85.0,
            crit_pct: 95.0,
            inode_warn_pct: 85.0,
            inode_crit_pct: 95.0,
            hysteresis_pct: 3.0,
            fill_warn_hours: 24.0,
            fill_crit_hours: 2.0,
            burst_bytes: 5 << 30,
            window: Duration::from_secs(600),
            min_fs_bytes: 1 << 30,
            // No reminders by default (spec MON-10): alert on crossing a
            // level, when clearly worse, and on recovery. 0 = never repeat.
            warn_repeat: Duration::ZERO,
            crit_repeat: Duration::ZERO,
            worsen_pct: 5.0,
            worsen_min_gap: Duration::from_secs(3600),
            ease_after: Duration::from_secs(120),
            fill_warn_history: Duration::from_secs(300),
            fill_crit_history: Duration::from_secs(180),
            wall_min_gap: Duration::from_secs(1800),
            wall_max_per_hour: 4,
            max_alerts_per_hour: 30,
            only_mounts: Vec::new(),
            fill_alerts: false,
            burst_alerts: false,
            wall_pct: 97.0,
            walk: true,
            walk_every: Duration::from_secs(3600),
            walk_min_gap: Duration::from_secs(600),
            walk_trigger_bytes: 1 << 30,
            walk_threads: 2,
            snapshot_dir: std::path::PathBuf::from(crate::snapshot::DEFAULT_DIR),
            auto: crate::auto::Policy::default(),
        }
    }
}

/// Parse sizes like "5G", "500M", "1T", "1024" (bytes, binary units).
pub fn parse_bytes(s: &str) -> Result<u64> {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num
        .trim()
        .parse()
        .with_context(|| format!("invalid size: {s}"))?;
    let mult: f64 = match unit
        .trim()
        .to_ascii_uppercase()
        .trim_end_matches("IB")
        .trim_end_matches('B')
    {
        "" => 1.0,
        "K" => 1024.0,
        "M" => 1024.0 * 1024.0,
        "G" => 1024.0 * 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => anyhow::bail!("unknown size unit: {other}"),
    };
    anyhow::ensure!(n >= 0.0, "size must not be negative");
    Ok((n * mult) as u64)
}

impl Settings {
    /// Read `DUX_*` keys from the notify config map; missing keys keep defaults.
    pub fn from_config(c: &NotifyConfig) -> Result<Settings> {
        let mut s = Settings::default();
        let get = |k: &str| {
            c.raw
                .get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let pct = |k: &str, d: f64| -> Result<f64> {
            match get(k) {
                Some(v) => {
                    let x: f64 = v
                        .trim_end_matches('%')
                        .parse()
                        .with_context(|| format!("{k}={v}"))?;
                    anyhow::ensure!((0.0..=100.0).contains(&x), "{k} must be 0-100");
                    Ok(x)
                }
                None => Ok(d),
            }
        };
        let dur = |k: &str, d: Duration| -> Result<Duration> {
            match get(k) {
                Some(v) => Ok(Duration::from_secs(
                    crate::util::parse_duration(&v).with_context(|| format!("{k}={v}"))? as u64,
                )),
                None => Ok(d),
            }
        };
        let num = |k: &str, d: f64| -> Result<f64> {
            match get(k) {
                Some(v) => v.parse().with_context(|| format!("{k}={v}")),
                None => Ok(d),
            }
        };
        s.interval = dur("DUX_SENTINEL_INTERVAL", s.interval)?;
        s.fast_interval = dur("DUX_SENTINEL_FAST_INTERVAL", s.fast_interval)?;
        s.warn_pct = pct("DUX_WARN_PCT", s.warn_pct)?;
        s.crit_pct = pct("DUX_CRIT_PCT", s.crit_pct)?;
        s.inode_warn_pct = pct("DUX_INODE_WARN_PCT", s.inode_warn_pct)?;
        s.inode_crit_pct = pct("DUX_INODE_CRIT_PCT", s.inode_crit_pct)?;
        s.hysteresis_pct = pct("DUX_HYSTERESIS_PCT", s.hysteresis_pct)?;
        s.fill_warn_hours = num("DUX_FILL_WARN_HOURS", s.fill_warn_hours)?;
        s.fill_crit_hours = num("DUX_FILL_CRIT_HOURS", s.fill_crit_hours)?;
        if let Some(v) = get("DUX_BURST") {
            s.burst_bytes = parse_bytes(&v).with_context(|| format!("DUX_BURST={v}"))?;
        }
        s.window = dur("DUX_BURST_WINDOW", s.window)?;
        s.warn_repeat = dur("DUX_WARN_REPEAT", s.warn_repeat)?;
        s.crit_repeat = dur("DUX_CRIT_REPEAT", s.crit_repeat)?;
        s.worsen_pct = num("DUX_WORSEN_PCT", s.worsen_pct)?;
        s.worsen_min_gap = dur("DUX_WORSEN_MIN_GAP", s.worsen_min_gap)?;
        s.ease_after = dur("DUX_EASE_AFTER", s.ease_after)?;
        s.fill_warn_history = dur("DUX_FILL_WARN_HISTORY", s.fill_warn_history)?;
        s.fill_crit_history = dur("DUX_FILL_CRIT_HISTORY", s.fill_crit_history)?;
        s.wall_min_gap = dur("DUX_WALL_MIN_GAP", s.wall_min_gap)?;
        s.wall_max_per_hour = num("DUX_WALL_MAX_PER_HOUR", s.wall_max_per_hour as f64)? as usize;
        s.max_alerts_per_hour =
            num("DUX_MAX_ALERTS_PER_HOUR", s.max_alerts_per_hour as f64)? as usize;
        let yes = |v: &str| matches!(v.to_ascii_lowercase().as_str(), "1" | "yes" | "true" | "on");
        if let Some(v) = get("DUX_FILL_ALERTS") {
            s.fill_alerts = yes(&v);
        }
        if let Some(v) = get("DUX_BURST_ALERTS") {
            s.burst_alerts = yes(&v);
        }
        s.wall_pct = pct("DUX_WALL_PCT", s.wall_pct)?;
        if let Some(v) = get("DUX_WALK") {
            s.walk = matches!(v.to_ascii_lowercase().as_str(), "1" | "yes" | "true" | "on");
        }
        s.walk_every = dur("DUX_WALK_EVERY", s.walk_every)?;
        s.walk_min_gap = dur("DUX_WALK_MIN_GAP", s.walk_min_gap)?;
        if let Some(v) = get("DUX_WALK_TRIGGER") {
            s.walk_trigger_bytes =
                parse_bytes(&v).with_context(|| format!("DUX_WALK_TRIGGER={v}"))?;
        }
        s.walk_threads = (num("DUX_WALK_THREADS", s.walk_threads as f64)? as usize).clamp(1, 16);
        s.auto = crate::auto::Policy::from_raw(&get)?;
        if get("DUX_AUTO_CLEANUP_LEVEL").is_some_and(|v| v != "0") {
            // AUTO-1: the old level setting never turns the new cleanup on.
            tracing::warn!(
                "DUX_AUTO_CLEANUP_LEVEL is no longer used; automatic cleanup now needs approved folders and actions: run dux setup"
            );
        }
        if let Some(v) = get("DUX_SNAPSHOT_DIR") {
            s.snapshot_dir = std::path::PathBuf::from(v);
        }
        if let Some(v) = get("DUX_MOUNTS") {
            s.only_mounts = v
                .split(',')
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
        }
        anyhow::ensure!(
            s.warn_pct < s.crit_pct,
            "DUX_WARN_PCT must be below DUX_CRIT_PCT"
        );
        anyhow::ensure!(
            s.inode_warn_pct < s.inode_crit_pct,
            "DUX_INODE_WARN_PCT must be below DUX_INODE_CRIT_PCT"
        );
        anyhow::ensure!(
            s.fill_crit_hours < s.fill_warn_hours,
            "DUX_FILL_CRIT_HOURS must be below DUX_FILL_WARN_HOURS"
        );
        anyhow::ensure!(
            s.interval >= Duration::from_secs(1),
            "DUX_SENTINEL_INTERVAL must be at least 1s"
        );
        // A zero fast interval or walk period would busy-loop the daemon
        // (sleep(0) and back-to-back walks).
        anyhow::ensure!(
            s.fast_interval >= Duration::from_secs(1),
            "DUX_SENTINEL_FAST_INTERVAL must be at least 1s"
        );
        anyhow::ensure!(
            s.walk_every >= Duration::from_secs(1),
            "DUX_WALK_EVERY must be at least 1s"
        );
        Ok(s)
    }
}

/// The snapshot directory the running sentinel uses: the `DUX_SNAPSHOT_DIR`
/// override, else the built-in default. Readers (cache, web health) must use
/// the same location as the writer.
pub fn configured_snapshot_dir() -> std::path::PathBuf {
    std::env::var_os("DUX_SNAPSHOT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(crate::snapshot::DEFAULT_DIR))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub path: String,
    pub fstype: String,
    pub device: String,
    pub dev_id: String,
}

/// How a mount is named in alert titles: a tmpfs says it is memory, not a
/// disk (spec MON-11).
pub fn mount_name(m: &Mount) -> String {
    if m.fstype != "tmpfs" {
        return m.path.clone();
    }
    let what = match m.path.as_str() {
        "/dev/shm" => "shared memory",
        "/run" => "runtime files",
        _ => "temporary files",
    };
    format!("{} ({what}, tmpfs in RAM)", m.path)
}

/// What fills a tmpfs: its biggest entries, and the space held by files
/// that were deleted but are still open or mapped (common in /dev/shm).
pub fn tmpfs_contents(path: &str, used: u64, n: usize) -> String {
    let Ok((tree, _)) = crate::walker::walk_with(path, 1, crate::walker::WalkOptions::default())
    else {
        return String::new();
    };
    let mut items: Vec<(String, u64)> = tree
        .root
        .children
        .iter()
        .map(|c| (format!("{}/", c.name), c.total_bytes))
        .chain(
            tree.root
                .top_files
                .iter()
                .map(|f| (f.name.to_string(), f.bytes)),
        )
        .filter(|(_, b)| *b > 0)
        .collect();
    items.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
    let mut out = String::new();
    if !items.is_empty() {
        let list: Vec<String> = items
            .iter()
            .take(n)
            .map(|(name, b)| format!("{name} {}", h(*b)))
            .collect();
        out.push_str(&format!(". Biggest in {path}: {}", list.join(", ")));
    }
    let hidden = used.saturating_sub(tree.root.total_bytes);
    if hidden >= 64 << 20 && hidden >= used / 10 {
        out.push_str(&format!(
            ". {} is held by deleted files still open or mapped",
            h(hidden)
        ));
        let who = deleted_holders(path, 3);
        if !who.is_empty() {
            out.push_str(&format!(
                " by {}; it is freed when they exit",
                who.join(", ")
            ));
        }
    }
    out.push_str(". It uses RAM and swap, and is emptied on reboot");
    out
}

/// Processes holding deleted files under `path` open or mapped, as
/// "name (pid N)", the most files first.
fn deleted_holders(path: &str, n: usize) -> Vec<String> {
    let prefix = format!("{}/", path.trim_end_matches('/'));
    let mut found: Vec<(usize, String)> = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let mut files = std::collections::HashSet::new();
        let maps = std::fs::read_to_string(e.path().join("maps")).unwrap_or_default();
        for l in maps.lines() {
            if let Some(i) = l.find(&prefix) {
                if l.ends_with(" (deleted)") {
                    files.insert(l[i..].to_string());
                }
            }
        }
        for fd in std::fs::read_dir(e.path().join("fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(t) = std::fs::read_link(fd.path()) {
                let t = t.to_string_lossy().into_owned();
                if t.starts_with(&prefix) && t.ends_with(" (deleted)") {
                    files.insert(t);
                }
            }
        }
        if !files.is_empty() {
            let comm = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default();
            found.push((files.len(), format!("{} (pid {pid})", comm.trim())));
        }
    }
    found.sort_by_key(|(c, _)| std::cmp::Reverse(*c));
    found.into_iter().take(n).map(|(_, w)| w).collect()
}

/// Unescape the octal escapes mountinfo uses for spaces and the like.
pub(crate) fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') as u32 * 64
                + (b[i + 2] - b'0') as u32 * 8
                + (b[i + 3] - b'0') as u32;
            if let Ok(v) = u8::try_from(v) {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Real filesystems from /proc/self/mountinfo, one entry per device (the
/// shortest mount path wins, so bind mounts are not reported twice).
/// `path` is `dir` or inside it (a path-boundary prefix test).
fn under(path: &str, dir: &str) -> bool {
    path == dir || path.starts_with(&format!("{dir}/"))
}

pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
    let mut by_dev: HashMap<String, Mount> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let lf: Vec<&str> = left.split(' ').collect();
        let rf: Vec<&str> = right.split(' ').collect();
        if lf.len() < 5 || rf.len() < 2 {
            continue;
        }
        let dev_id = lf[2].to_string();
        let path = unescape_mount(lf[4]);
        let fstype = rf[0].to_string();
        let device = unescape_mount(rf[1]);
        if SKIP_FSTYPES.contains(&fstype.as_str()) || under(&path, "/proc") || under(&path, "/sys")
        {
            continue;
        }
        // tmpfs is watched only where filling it breaks things.
        if fstype == "tmpfs" && !matches!(path.as_str(), "/tmp" | "/run" | "/dev/shm" | "/var/tmp")
        {
            continue;
        }
        let m = Mount {
            path,
            fstype,
            device,
            dev_id: dev_id.clone(),
        };
        match by_dev.get(&dev_id) {
            Some(existing) if existing.path.len() <= m.path.len() => {}
            Some(_) => {
                by_dev.insert(dev_id, m);
            }
            None => {
                order.push(dev_id.clone());
                by_dev.insert(dev_id, m);
            }
        }
    }
    order
        .into_iter()
        .filter_map(|d| by_dev.remove(&d))
        .collect()
}

/// The sentinel's report for `/metrics` and `/api/v1/health`, rewritten
/// every check (in the snapshot folder).
pub const STATUS_FILE: &str = "status.json";

/// Write the status report atomically.
fn write_status(dir: &std::path::Path, v: &serde_json::Value) {
    let _ = std::fs::create_dir_all(dir);
    let tmp = dir.join(format!("{STATUS_FILE}.new"));
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(STATUS_FILE));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Usage {
    pub total: u64,
    pub used: u64,
    /// Space available to unprivileged users (what `df` shows as Avail).
    pub avail: u64,
    pub inodes_total: u64,
    pub inodes_used: u64,
    pub readonly: bool,
}

impl Usage {
    /// Used percentage the way `df` computes it: used / (used + avail).
    pub fn used_pct(&self) -> f64 {
        let denom = self.used + self.avail;
        if denom == 0 {
            0.0
        } else {
            self.used as f64 * 100.0 / denom as f64
        }
    }
    pub fn inode_pct(&self) -> Option<f64> {
        (self.inodes_total > 0).then(|| self.inodes_used as f64 * 100.0 / self.inodes_total as f64)
    }
}

/// Checks that have not returned yet, with their start time (a hung network
/// share). Held in one map so the check-and-insert is atomic: duplicate
/// worker threads cannot be spawned for the same mount.
static STATVFS_IN_FLIGHT: std::sync::Mutex<Vec<(String, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

/// Filesystem usage, but never blocking for more than 3 seconds: a dead NFS
/// or CIFS server makes statvfs hang forever, and one hung mount must not stop
/// alerts for every other disk.
pub fn statvfs(path: &str) -> Result<Usage> {
    statvfs_within(path, std::time::Duration::from_secs(3))
}

pub fn statvfs_within(path: &str, limit: std::time::Duration) -> Result<Usage> {
    {
        let mut flight = STATVFS_IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, start)) = flight.iter().find(|(p, _)| p == path) {
            if start.elapsed() >= limit {
                anyhow::bail!("{path} is not responding (an earlier check is still waiting; a network filesystem may be down)");
            }
            // A concurrent caller is already checking this mount; skip this
            // round rather than report a false "not responding".
            anyhow::bail!("{path}: another usage check is already running");
        }
        flight.push((path.to_string(), std::time::Instant::now()));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let p = path.to_string();
    let spawned = std::thread::Builder::new()
        .name("dux-statvfs".into())
        .spawn(move || {
            let r = statvfs_now(&p);
            STATVFS_IN_FLIGHT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(x, _)| x != &p);
            let _ = tx.send(r);
        });
    if spawned.is_err() {
        STATVFS_IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(x, _)| x != path);
        return statvfs_now(path);
    }
    match rx.recv_timeout(limit) {
        Ok(r) => r,
        Err(_) => anyhow::bail!(
            "{path} is not responding after {}s (a network filesystem may be down)",
            limit.as_secs()
        ),
    }
}

// Field widths differ between glibc and musl, so the casts are kept.
#[allow(clippy::unnecessary_cast)]
fn statvfs_now(path: &str) -> Result<Usage> {
    let c = CString::new(path).context("mount path contains NUL")?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: c is a valid NUL-terminated path; st is written by the kernel on success.
    let rc = unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("statvfs {path}"));
    }
    // SAFETY: statvfs returned 0, so the struct is initialized.
    let st = unsafe { st.assume_init() };
    let frsize = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    let blocks = st.f_blocks as u64;
    let bfree = st.f_bfree as u64;
    let bavail = st.f_bavail as u64;
    Ok(Usage {
        total: blocks.saturating_mul(frsize),
        used: blocks.saturating_sub(bfree).saturating_mul(frsize),
        avail: bavail.saturating_mul(frsize),
        inodes_total: st.f_files as u64,
        inodes_used: (st.f_files as u64).saturating_sub(st.f_ffree as u64),
        readonly: (st.f_flag as u64) & (libc::ST_RDONLY as u64) != 0,
    })
}

/// Level of one condition, ordered so higher is worse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Warning,
    Critical,
}

impl Level {
    fn severity(self) -> Severity {
        match self {
            Level::Ok => Severity::Recovered,
            Level::Warning => Severity::Warning,
            Level::Critical => Severity::Critical,
        }
    }
}

#[derive(Clone, Debug)]
struct CondState {
    level: Level,
    last_sent: i64,
    last_value: f64,
    /// When the value first fell to a lower level; the level steps down
    /// only after it stays there for `ease_after`.
    lower_since: Option<i64>,
}

/// What counts as "clearly worse" for an early repeat.
#[derive(Clone, Copy, Debug)]
enum Worse {
    /// The value rose by this many points (percentages).
    Points(f64),
    /// The value fell to half (time left).
    Halves,
    /// The value doubled (bytes grown).
    Doubles,
}

/// What the sentinel decided to send this tick.
#[derive(Clone, Debug)]
pub struct Decision {
    pub alert: Alert,
    pub wall: bool,
}

/// Between two judgements of a mount, the 2 s samples (spec RT-1): the
/// highest use seen, for spike alerts (RT-3), and recent samples, for the
/// fast-growth check (RT-2).
#[derive(Default)]
pub struct Sampler {
    peaks: HashMap<String, Peak>,
    recent: HashMap<String, VecDeque<(i64, u64, u64)>>,
    spike_sent: HashMap<String, i64>,
}

/// The highest use of one mount since its last judgement.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Peak {
    pub pct: f64,
    pub at: i64,
    pub used: u64,
    pub inode_pct: f64,
    /// Seconds the space stayed at or above the warning level.
    pub secs_above_warn: i64,
}

/// How often free space is sampled between judgements (spec RT-1).
pub const SAMPLE_EVERY: std::time::Duration = std::time::Duration::from_secs(2);
/// A disk that would be full within this many seconds is judged every sample (RT-2).
pub const FAST_FILL_SECS: f64 = 600.0;

fn raw_level(pct: f64, warn: f64, crit: f64) -> Level {
    if pct >= crit {
        Level::Critical
    } else if pct >= warn {
        Level::Warning
    } else {
        Level::Ok
    }
}

impl Sampler {
    pub fn sample(&mut self, path: &str, u: &Usage, now: i64, warn_pct: f64) {
        let pct = u.used_pct();
        let p = self.peaks.entry(path.to_string()).or_default();
        if pct > p.pct {
            p.pct = pct;
            p.at = now;
            p.used = u.used;
        }
        if let Some(ip) = u.inode_pct() {
            p.inode_pct = p.inode_pct.max(ip);
        }
        if pct >= warn_pct {
            p.secs_above_warn += SAMPLE_EVERY.as_secs() as i64;
        }
        let r = self.recent.entry(path.to_string()).or_default();
        r.push_back((now, u.used, u.avail));
        while r.front().is_some_and(|&(t, _, _)| now - t > 60) {
            r.pop_front();
        }
    }

    /// Would this disk be full within `FAST_FILL_SECS` at its rate over the
    /// last minute (at least 6 s of samples)?
    pub fn fast(&self, path: &str) -> bool {
        let Some(r) = self.recent.get(path) else {
            return false;
        };
        let (Some(&(t0, u0, _)), Some(&(t1, u1, avail))) = (r.front(), r.back()) else {
            return false;
        };
        if t1 - t0 < 6 || u1 <= u0 {
            return false;
        }
        let rate = (u1 - u0) as f64 / (t1 - t0) as f64;
        avail as f64 / rate < FAST_FILL_SECS
    }

    /// Bytes per second over the last minute of samples (at least 20 s).
    pub fn rate(&self, path: &str) -> Option<f64> {
        let r = self.recent.get(path)?;
        let (&(t0, u0, _), &(t1, u1, _)) = (r.front()?, r.back()?);
        (t1 - t0 >= 20).then(|| (u1 as f64 - u0 as f64) / (t1 - t0) as f64)
    }

    /// The peak since the last judgement; the next judgement starts afresh.
    pub fn take(&mut self, path: &str) -> Option<Peak> {
        self.peaks.remove(path)
    }

    /// A level reached by a spike that already went back down (spec RT-3):
    /// alerted once per mount per 10 minutes, and only when no alert at that
    /// level is active already.
    #[allow(clippy::too_many_arguments)]
    pub fn spike_alert(
        &mut self,
        path: &str,
        peak: &Peak,
        now_usage: &Usage,
        active: Level,
        s: &Settings,
        host: &str,
        writers: &str,
        now: i64,
    ) -> Option<Alert> {
        let now_pct = now_usage.used_pct();
        let peak_lvl = raw_level(peak.pct, s.warn_pct, s.crit_pct);
        if peak_lvl == Level::Ok
            || peak_lvl <= raw_level(now_pct, s.warn_pct, s.crit_pct)
            || peak_lvl <= active
        {
            return None;
        }
        let key = format!("spike:{path}");
        if self.spike_sent.get(&key).is_some_and(|t| now - *t < 600) {
            return None;
        }
        self.spike_sent.insert(key.clone(), now);
        let freed = peak.used.saturating_sub(now_usage.used);
        let mut body = format!(
            "{path} reached {:.0}% full {} s ago (about {} s at or above {:.0}%), now {now_pct:.0}%. About {} was written and freed again: apps may have failed with \"No space left on device\".",
            peak.pct,
            (now - peak.at).max(0),
            peak.secs_above_warn.max(SAMPLE_EVERY.as_secs() as i64),
            s.warn_pct,
            h(freed)
        );
        if !writers.is_empty() {
            body.push_str(&format!("\nRecent writers: {writers}"));
        }
        Some(Alert {
            severity: peak_lvl.severity(),
            title: format!("{path} spiked to {:.0}% full and went back", peak.pct),
            body,
            key,
            host: host.to_string(),
        })
    }
}

pub struct Sentinel {
    pub settings: Settings,
    host: String,
    history: HashMap<String, VecDeque<(i64, u64)>>,
    conds: HashMap<String, CondState>,
    last_wall: HashMap<String, i64>,
    walls: VecDeque<i64>,
    sent: VecDeque<i64>,
    suppressed: usize,
    /// Alert keys allowed to broadcast with wall this tick: space or inode
    /// alerts on a disk that is critically full.
    wall_eligible: std::collections::HashSet<String>,
    /// Keys already past the broadcast level (crossing it is a step of its
    /// own and always alerts once, whatever the "worse" rule says).
    past_wall: std::collections::HashSet<String>,
    was_readonly: HashMap<String, bool>,
}

fn hours_text(h: f64) -> String {
    if h < 1.0 {
        format!("about {:.0} min", (h * 60.0).max(1.0))
    } else if h < 48.0 {
        format!("about {h:.1} h")
    } else {
        format!("about {:.1} days", h / 24.0)
    }
}

fn h(b: u64) -> String {
    crate::util::human(b.min(i64::MAX as u64) as i64)
}

impl Sentinel {
    pub fn new(settings: Settings, host: String) -> Sentinel {
        Sentinel {
            settings,
            host,
            history: HashMap::new(),
            conds: HashMap::new(),
            last_wall: HashMap::new(),
            walls: VecDeque::new(),
            sent: VecDeque::new(),
            suppressed: 0,
            wall_eligible: Default::default(),
            past_wall: Default::default(),
            was_readonly: HashMap::new(),
        }
    }

    /// Bytes per second over the window, using the oldest sample in it.
    fn growth(&self, mount: &str, now: i64) -> Option<(f64, u64, i64)> {
        let hist = self.history.get(mount)?;
        let (t0, u0) = *hist.front()?;
        let (t1, u1) = *hist.back()?;
        let span = t1 - t0;
        // Need at least a minute of history before trusting a rate.
        if span < 60 || t1 != now {
            return None;
        }
        let grew = u1.saturating_sub(u0);
        Some((grew as f64 / span as f64, grew, span))
    }

    /// Decide on one condition. Returns an alert when it should be sent.
    ///
    /// - Entering a worse level alerts at once.
    /// - The same level repeats after `warn_repeat`/`crit_repeat`, or sooner
    ///   when the value gets clearly worse, but never sooner than
    ///   `worsen_min_gap` after the previous alert.
    /// - Stepping down (critical to warning, or clearing) happens only after
    ///   the lower level has held for `ease_after`, so a value bouncing around
    ///   a threshold cannot flap.
    #[allow(clippy::too_many_arguments)]
    fn judge(
        &mut self,
        key: String,
        level: Level,
        value: f64,
        worse: Worse,
        title: String,
        body: String,
        now: i64,
    ) -> Option<Alert> {
        let s = &self.settings;
        let mut st = self.conds.get(&key).cloned().unwrap_or(CondState {
            level: Level::Ok,
            last_sent: 0,
            last_value: value,
            lower_since: None,
        });
        if level >= st.level {
            st.lower_since = None;
        }
        if level < st.level {
            let since = *st.lower_since.get_or_insert(now);
            if now - since < s.ease_after.as_secs() as i64 {
                self.conds.insert(key, st);
                return None;
            }
            let alert = Alert {
                severity: if level == Level::Ok {
                    Severity::Recovered
                } else {
                    level.severity()
                },
                title,
                body,
                key: key.clone(),
                host: self.host.clone(),
            };
            if level == Level::Ok {
                self.conds.remove(&key);
            } else {
                self.conds.insert(
                    key,
                    CondState {
                        level,
                        last_sent: now,
                        last_value: value,
                        lower_since: None,
                    },
                );
            }
            return Some(alert);
        }
        if level == Level::Ok {
            return None;
        }
        let escalated = level > st.level;
        let repeat = if level == Level::Critical {
            s.crit_repeat
        } else {
            s.warn_repeat
        };
        let clearly_worse = match worse {
            Worse::Points(p) => value >= st.last_value + p,
            Worse::Halves => value <= st.last_value / 2.0,
            Worse::Doubles => value >= st.last_value * 2.0,
        };
        let since_sent = now - st.last_sent;
        let worsened = clearly_worse && since_sent >= s.worsen_min_gap.as_secs() as i64;
        let reminder = repeat.as_secs() > 0 && since_sent >= repeat.as_secs() as i64;
        if escalated || reminder || worsened {
            self.conds.insert(
                key.clone(),
                CondState {
                    level,
                    last_sent: now,
                    last_value: value,
                    lower_since: None,
                },
            );
            Some(Alert {
                severity: level.severity(),
                title,
                body,
                key,
                host: self.host.clone(),
            })
        } else {
            self.conds.insert(key, st);
            None
        }
    }

    /// The first sample past the broadcast level is a step of its own: make
    /// the next judgement see it as clearly worse, so it alerts (and can
    /// broadcast) once. Re-armed after dropping below the level minus the
    /// hysteresis.
    fn mark_wall_crossing(&mut self, key: &str, value: f64, now: i64) {
        let s = &self.settings;
        if value >= s.wall_pct {
            if self.past_wall.insert(key.to_string()) {
                let (gap, worse) = (s.worsen_min_gap.as_secs() as i64, s.worsen_pct);
                if let Some(st) = self.conds.get_mut(key) {
                    st.last_value = st.last_value.min(value - worse - 1.0);
                    st.last_sent = st.last_sent.min(now - gap);
                }
            }
        } else if value < s.wall_pct - s.hysteresis_pct {
            self.past_wall.remove(key);
        }
    }

    /// Conditions at warning or critical now: (key, severity label).
    pub fn active(&self) -> Vec<(String, &'static str)> {
        let mut v: Vec<(String, &'static str)> = self
            .conds
            .iter()
            .filter(|(_, c)| c.level != Level::Ok)
            .map(|(k, c)| (k.clone(), c.level.severity().label()))
            .collect();
        v.sort();
        v
    }

    /// Run a health-probe finding through the same alert logic.
    pub(crate) fn feed(
        &mut self,
        f: crate::probes::Finding,
        doubles: bool,
        now: i64,
    ) -> Option<Alert> {
        let worse = if doubles {
            Worse::Doubles
        } else {
            Worse::Points(1.0)
        };
        self.judge(f.key, f.level, f.value, worse, f.title, f.body, now)
    }

    /// The level currently held for an alert key (Ok when none).
    pub fn level_of(&self, key: &str) -> Level {
        self.conds.get(key).map(|c| c.level).unwrap_or(Level::Ok)
    }

    /// Hysteresis: once at a level, stay there until the value drops below
    /// the threshold by `hysteresis_pct` points.
    fn pct_level(&self, key: &str, pct: f64, warn: f64, crit: f64) -> Level {
        let current = self.conds.get(key).map(|c| c.level).unwrap_or(Level::Ok);
        let hy = self.settings.hysteresis_pct;
        if pct >= crit || (current == Level::Critical && pct > crit - hy) {
            Level::Critical
        } else if pct >= warn || (current >= Level::Warning && pct > warn - hy) {
            Level::Warning
        } else {
            Level::Ok
        }
    }

    /// Feed one sample for one mount; returns alerts to send.
    pub fn observe(&mut self, m: &Mount, u: &Usage, now: i64) -> Vec<Alert> {
        let mut out = Vec::new();
        let path = m.path.clone();

        // History for growth, trimmed to the window.
        let window = self.settings.window.as_secs() as i64;
        let hist = self.history.entry(path.clone()).or_default();
        hist.push_back((now, u.used));
        while hist.front().is_some_and(|&(t, _)| now - t > window) {
            hist.pop_front();
        }

        let pct = u.used_pct();
        let size_line = format!(
            "used {} of {} ({pct:.1}%), {} free",
            h(u.used),
            h(u.total),
            h(u.avail)
        );

        // space
        let key = format!("space:{path}");
        if pct >= self.settings.wall_pct {
            self.wall_eligible.insert(key.clone());
        }
        self.mark_wall_crossing(&key, pct, now);
        let lvl = self.pct_level(&key, pct, self.settings.warn_pct, self.settings.crit_pct);
        let name = mount_name(m);
        let title = if lvl == Level::Ok {
            format!("{name} is back to {pct:.0}% full")
        } else {
            format!("{name} is {pct:.0}% full")
        };
        if let Some(mut a) = self.judge(
            key,
            lvl,
            pct,
            Worse::Points(self.settings.worsen_pct),
            title,
            size_line.clone(),
            now,
        ) {
            // A tmpfs is in RAM: walking it costs milliseconds, so say what
            // fills it (spec MON-11). Only when an alert is actually sent.
            if m.fstype == "tmpfs" && lvl != Level::Ok {
                a.body.push_str(&tmpfs_contents(&path, u.used, 5));
            }
            out.push(a);
        }

        // inodes
        if let Some(ip) = u.inode_pct() {
            let key = format!("inodes:{path}");
            if ip >= self.settings.wall_pct {
                self.wall_eligible.insert(key.clone());
            }
            self.mark_wall_crossing(&key, ip, now);
            let lvl = self.pct_level(
                &key,
                ip,
                self.settings.inode_warn_pct,
                self.settings.inode_crit_pct,
            );
            let title = if lvl == Level::Ok {
                format!("{name} inodes back to {ip:.0}%")
            } else {
                format!("{name} is out of inodes soon: {ip:.0}% used")
            };
            let body = format!(
                "{} of {} inodes used; new files will fail when inodes run out even if space is free",
                u.inodes_used, u.inodes_total
            );
            if let Some(a) = self.judge(
                key,
                lvl,
                ip,
                Worse::Points(self.settings.worsen_pct),
                title,
                body,
                now,
            ) {
                out.push(a);
            }
        }

        // growth-based conditions
        if u.total >= self.settings.min_fs_bytes
            && (self.settings.fill_alerts || self.settings.burst_alerts)
        {
            if let Some((rate, grew, span)) = self.growth(&path, now) {
                // fill
                let key = format!("fill:{path}");
                let hours = if rate > 0.0 {
                    u.avail as f64 / rate / 3600.0
                } else {
                    f64::INFINITY
                };
                let current = self.conds.get(&key).map(|c| c.level).unwrap_or(Level::Ok);
                let enough_history = span >= self.settings.fill_warn_history.as_secs() as i64;
                let crit_history = span >= self.settings.fill_crit_history.as_secs() as i64;
                let lvl = if hours <= self.settings.fill_crit_hours
                    && (crit_history || current == Level::Critical)
                {
                    Level::Critical
                } else if (hours <= self.settings.fill_warn_hours
                    && (enough_history || current >= Level::Warning))
                    || (current >= Level::Warning && hours <= self.settings.fill_warn_hours * 1.5)
                {
                    Level::Warning
                } else {
                    Level::Ok
                };
                let lvl = if self.settings.fill_alerts {
                    lvl
                } else {
                    Level::Ok
                };
                let title = if lvl == Level::Ok {
                    format!("{path} is no longer on track to fill")
                } else {
                    format!("{path} will be full in {}", hours_text(hours))
                };
                let body = format!(
                    "growing {}/h over the last {} min; {size_line}",
                    h((rate * 3600.0) as u64),
                    span / 60
                );
                if let Some(a) = self.judge(key, lvl, hours, Worse::Halves, title, body, now) {
                    out.push(a);
                }

                // burst
                let key = format!("burst:{path}");
                let lvl = if grew >= self.settings.burst_bytes {
                    Level::Warning
                } else {
                    Level::Ok
                };
                let lvl = if self.settings.burst_alerts {
                    lvl
                } else {
                    Level::Ok
                };
                let title = if lvl == Level::Ok {
                    format!("{path} growth burst has stopped")
                } else {
                    format!("{path} grew {} in {} min", h(grew), span / 60)
                };
                let body = format!(
                    "burst threshold {} per {} min; {size_line}",
                    h(self.settings.burst_bytes),
                    window / 60
                );
                if let Some(a) = self.judge(key, lvl, grew as f64, Worse::Doubles, title, body, now)
                {
                    out.push(a);
                }
            }
        }

        // readonly: only a change from writable to read-only is an alert.
        let was = self.was_readonly.insert(path.clone(), u.readonly);
        let key = format!("readonly:{path}");
        match (was, u.readonly) {
            (Some(false), true) => {
                if let Some(a) = self.judge(key, Level::Critical, 1.0, Worse::Points(1.0),
                    format!("{path} has become read-only"),
                    format!("{} ({}) was writable and is now read-only, usually after filesystem errors; check the kernel log", m.device, m.fstype),
                    now,
                ) {
                    out.push(a);
                }
            }
            (_, false) if self.conds.contains_key(&key) => {
                if let Some(a) = self.judge(key, Level::Ok, 0.0, Worse::Points(1.0), format!("{path} is writable again"), String::new(), now) {
                    out.push(a);
                }
            }
            _ => {}
        }
        out
    }

    /// Global flood control and the wall decision.
    pub fn admit(&mut self, alerts: Vec<Alert>, now: i64) -> Vec<Decision> {
        while self.sent.front().is_some_and(|&t| now - t >= 3600) {
            self.sent.pop_front();
        }
        while self.walls.front().is_some_and(|&t| now - t >= 3600) {
            self.walls.pop_front();
        }
        let mut out = Vec::new();
        for mut a in alerts {
            // Criticals always go out; others respect the hourly cap.
            if a.severity != Severity::Critical
                && self.sent.len() >= self.settings.max_alerts_per_hour
            {
                self.suppressed += 1;
                continue;
            }
            if self.suppressed > 0 {
                a.body.push_str(&format!(
                    "\n({} lower-priority alerts were held back in the last hour)",
                    self.suppressed
                ));
                self.suppressed = 0;
            }
            self.sent.push_back(now);
            let mut wall = false;
            if a.severity == Severity::Critical && self.wall_eligible.contains(&a.key) {
                let mount = a
                    .key
                    .split_once(':')
                    .map(|(_, m)| m.to_string())
                    .unwrap_or_default();
                let gap_ok = self
                    .last_wall
                    .get(&mount)
                    .is_none_or(|&t| now - t >= self.settings.wall_min_gap.as_secs() as i64);
                if gap_ok && self.walls.len() < self.settings.wall_max_per_hour {
                    wall = true;
                    self.last_wall.insert(mount, now);
                    self.walls.push_back(now);
                }
            }
            out.push(Decision { alert: a, wall });
        }
        self.wall_eligible.clear();
        out
    }
}

/// Network and FUSE filesystems: one remote disk is often mounted several
/// times, and each mount gets its own device number.
pub fn is_remote(fstype: &str) -> bool {
    fstype.starts_with("fuse")
        || matches!(
            fstype,
            "nfs" | "nfs4" | "cifs" | "smb3" | "smbfs" | "9p" | "ceph" | "glusterfs" | "sshfs"
        )
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown-host".to_string())
}

fn now_secs() -> i64 {
    crate::util::now_secs()
}

fn mounts(settings: &Settings) -> Result<Vec<Mount>> {
    let text =
        std::fs::read_to_string("/proc/self/mountinfo").context("reading /proc/self/mountinfo")?;
    let mut ms = parse_mountinfo(&text);
    if !settings.only_mounts.is_empty() {
        ms.retain(|m| settings.only_mounts.contains(&m.path));
    }
    Ok(ms)
}

/// Mount points that exist in this process's mount namespace but not in the
/// system's (pid 1): a service sandbox hiding real folders from the walk.
pub fn hidden_by_sandbox() -> Vec<String> {
    let mine = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let host = std::fs::read_to_string("/proc/1/mountinfo").unwrap_or_default();
    if host.is_empty() {
        return Vec::new();
    }
    let paths = |t: &str| -> std::collections::HashSet<String> {
        t.lines()
            .filter_map(|l| l.split(' ').nth(4))
            .map(unescape_mount)
            .collect()
    };
    let host = paths(&host);
    let mut v: Vec<String> = paths(&mine)
        .into_iter()
        .filter(|p| !host.contains(p) && !p.starts_with("/proc") && !p.starts_with("/sys"))
        .filter(|p| !p.starts_with("/run/") && !p.starts_with("/dev"))
        // The service's own state and log folders are bound in place: same files.
        .filter(|p| !p.starts_with("/var/lib/dux") && !p.starts_with("/var/log/dux"))
        .collect();
    v.sort();
    v
}

/// Whether a mount answers its usage check: a warning while it hangs (a
/// network filesystem whose server is gone), Ok when it answers again.
fn responding(path: &str, error: Option<&str>) -> crate::probes::Finding {
    crate::probes::Finding {
        key: format!("unresponsive:{path}"),
        level: if error.is_some() { Level::Warning } else { Level::Ok },
        value: 0.0,
        title: match error {
            Some(_) => format!("{path} is not responding"),
            None => format!("{path} is responding again"),
        },
        body: error.map_or_else(
            || "usage checks return normally".to_string(),
            |e| format!("{e}. Programs that touch it will hang; check the server or unmount it (umount -l {path})."),
        ),
    }
}

/// One line per mount, like a compact `df`, for `--once`.
pub fn snapshot_report(settings: &Settings) -> Result<String> {
    let mut s = format!(
        "{:<24} {:>10} {:>10} {:>10} {:>6} {:>7}\n",
        "MOUNT", "SIZE", "USED", "AVAIL", "USE%", "INODE%"
    );
    for m in mounts(settings)? {
        match statvfs(&m.path) {
            Ok(u) => s.push_str(&format!(
                "{:<24} {:>10} {:>10} {:>10} {:>5.1}% {:>7}\n",
                m.path,
                h(u.total),
                h(u.used),
                h(u.avail),
                u.used_pct(),
                u.inode_pct()
                    .map(|p| format!("{p:.1}%"))
                    .unwrap_or_else(|| "-".into())
            )),
            Err(e) => s.push_str(&format!("{:<24} error: {e:#}\n", m.path)),
        }
    }
    Ok(s)
}

/// Run until stopped. With `once`, take one sample, alert on thresholds
/// (growth needs history, so it is skipped) and exit.
pub fn run(cfg: &NotifyConfig, settings: Settings, once: bool) -> Result<()> {
    use crate::attrib::{self, WalkScheduler, Writers};
    let host = hostname();
    tracing::info!(
        channels = ?cfg.channels(),
        interval_s = settings.interval.as_secs(),
        warn_pct = settings.warn_pct,
        crit_pct = settings.crit_pct,
        walk = settings.walk,
        "dux sentinel started"
    );
    let mut mount_list = mounts(&settings)?;
    let walk_mounts = |ms: &[Mount]| -> Vec<String> {
        ms.iter()
            .filter(|m| attrib::walkable(&m.fstype))
            .map(|m| m.path.clone())
            .collect()
    };
    let mut sched = (settings.walk && !once && !cfg.dry_run).then(|| {
        let mut s = WalkScheduler::new(
            settings.walk_every.as_secs() as i64,
            settings.walk_min_gap.as_secs() as i64,
            settings.walk_trigger_bytes,
            settings.walk_threads,
            Some(settings.snapshot_dir.clone()),
        );
        s.load_snapshots(&walk_mounts(&mount_list));
        s
    });
    let mut writers = Writers::default();
    let mut sampler = Sampler::default();
    let mut hot_mounts: HashMap<String, bool> = HashMap::new();
    let journal_rx = (!once).then(crate::journal::follow);
    // Rescan where it grows (spec RT-7): only where walks are on.
    let mut rescanner = (sched.is_some() && !once)
        .then(|| crate::rescan::Rescanner::new(settings.snapshot_dir.clone()));
    let mut limiter = crate::journal::Limiter::default();
    let mut last_status = 0i64;
    let mut last_writers = 0i64;
    let mut next_check: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let mut latency = crate::probes::Latency::default();
    let disks = crate::probes::physical_disks();
    let (mut last_probe, mut last_smart, mut last_regrow) = (0i64, 0i64, 0i64);
    let mut last_auto: HashMap<String, i64> = HashMap::new();
    let auto_busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut auto_checked: Option<crate::auto::Policy> = None;
    // Growth per mount over at least a minute, for /metrics.
    let mut rate_prev: HashMap<String, (i64, u64)> = HashMap::new();
    let mut rates: HashMap<String, f64> = HashMap::new();
    let started = now_secs();
    let mut sentinel = Sentinel::new(settings, host.clone());
    let mut last_mount_refresh = now_secs();
    for h in hidden_by_sandbox() {
        tracing::warn!(
            "{h} is a mount only inside this service (sandbox); walks and snapshots cannot see what is there"
        );
    }
    crate::util::systemd_notify("READY=1\nSTATUS=watching free space and inodes");
    // Live reload (spec CFG-2, CFG-3): an edited config applies within one
    // tick; a broken one is logged with its line and the last good one stays.
    let mut cfg_now = cfg.clone();
    let watch = cfg.loaded.files.clone();
    let mut stamp = crate::config::stamp(&watch);
    loop {
        let now = now_secs();
        if !once && !watch.is_empty() {
            let st = crate::config::stamp(&watch);
            if st != stamp {
                stamp = st;
                match NotifyConfig::load_checked(&cfg.loaded.path) {
                    Ok((mut c, s)) => {
                        c.dry_run = cfg.dry_run;
                        let walk_changed = s.walk != sentinel.settings.walk
                            || s.walk_every != sentinel.settings.walk_every
                            || s.walk_min_gap != sentinel.settings.walk_min_gap
                            || s.walk_trigger_bytes != sentinel.settings.walk_trigger_bytes
                            || s.walk_threads != sentinel.settings.walk_threads
                            || s.snapshot_dir != sentinel.settings.snapshot_dir;
                        sentinel.settings = s;
                        cfg_now = c;
                        next_check.clear();
                        last_mount_refresh = 0;
                        if walk_changed {
                            let st = &sentinel.settings;
                            sched = (st.walk && !cfg_now.dry_run).then(|| {
                                let mut w = WalkScheduler::new(
                                    st.walk_every.as_secs() as i64,
                                    st.walk_min_gap.as_secs() as i64,
                                    st.walk_trigger_bytes,
                                    st.walk_threads,
                                    Some(st.snapshot_dir.clone()),
                                );
                                if let Ok(ms) = mounts(st) {
                                    w.load_snapshots(&walk_mounts(&ms));
                                }
                                w
                            });
                            // The rescanner writes into the snapshot dir too;
                            // recreate it so it follows a changed location.
                            rescanner = sched
                                .is_some()
                                .then(|| crate::rescan::Rescanner::new(st.snapshot_dir.clone()));
                        }
                        tracing::info!(
                            channels = ?cfg_now.channels(),
                            "configuration reloaded"
                        );
                    }
                    Err(e) => {
                        tracing::error!(
                            "configuration not applied, keeping the last good one: {e:#}"
                        );
                    }
                }
            }
        }
        let cfg = &cfg_now;
        if now - last_mount_refresh >= 60 {
            if let Ok(ms) = mounts(&sentinel.settings) {
                mount_list = ms;
                // Forget hot state for mounts that no longer exist; otherwise
                // one old hot mount keeps the 2 s writer scan running forever.
                hot_mounts.retain(|p, _| mount_list.iter().any(|m| &m.path == p));
            }
            last_mount_refresh = now;
        }
        let mut alerts = Vec::new();
        let mut used: Vec<(String, u64)> = Vec::new();
        let mut pcts: Vec<(String, f64)> = Vec::new();
        let mut seen_remote: Vec<(u64, u64, u64, u64)> = Vec::new();
        // Write failures and filesystem errors from the journal (spec RT-4).
        if let Some(rx) = &journal_rx {
            while let Ok(e) = rx.try_recv() {
                alerts.extend(limiter.alert(&e, &host, now));
            }
        }
        let mut any_fast = false;
        for m in &mount_list {
            // Adaptive checks (spec MON-1): every `interval` while a disk is
            // healthy, every `fast_interval` once it is past a warning level.
            // Between them, local disks are sampled every 2 s (RT-1) and a
            // disk filling fast is judged at once (RT-2).
            let due = !next_check.get(&m.path).is_some_and(|t| now < *t);
            if !due && is_remote(&m.fstype) {
                continue;
            }
            let r = statvfs(&m.path);
            if !due {
                match &r {
                    Ok(u) => {
                        sampler.sample(&m.path, u, now, sentinel.settings.warn_pct);
                        if !sampler.fast(&m.path) {
                            continue;
                        }
                    }
                    Err(_) => continue,
                }
            }
            match r {
                Ok(u)
                    if is_remote(&m.fstype) && {
                        let sig = (u.total, u.used, u.inodes_total, u.inodes_used);
                        let dup = seen_remote.contains(&sig);
                        seen_remote.push(sig);
                        dup
                    } =>
                {
                    // Another mount of the same remote filesystem: report it once.
                }
                Ok(u) => {
                    if attrib::walkable(&m.fstype) {
                        used.push((m.path.clone(), u.used));
                    }
                    pcts.push((m.path.clone(), u.used_pct()));
                    match rate_prev.get(&m.path).copied() {
                        Some((t0, u0)) if now - t0 >= 60 => {
                            rates.insert(
                                m.path.clone(),
                                (u.used as f64 - u0 as f64) / (now - t0) as f64,
                            );
                            rate_prev.insert(m.path.clone(), (now, u.used));
                        }
                        None => {
                            rate_prev.insert(m.path.clone(), (now, u.used));
                        }
                        _ => {}
                    }
                    if !is_remote(&m.fstype) {
                        sampler.sample(&m.path, &u, now, sentinel.settings.warn_pct);
                        any_fast |= sampler.fast(&m.path);
                        if let Some(p) = sampler.take(&m.path) {
                            let active = sentinel.level_of(&format!("space:{}", m.path));
                            let w = writers.recent_summary(3, now);
                            if let Some(a) = sampler.spike_alert(
                                &m.path,
                                &p,
                                &u,
                                active,
                                &sentinel.settings,
                                &host,
                                &w,
                                now,
                            ) {
                                alerts.push(a);
                            }
                        }
                    }
                    alerts.extend(sentinel.observe(m, &u, now));
                    let hot = u.used_pct() >= sentinel.settings.warn_pct
                        || u.inode_pct()
                            .is_some_and(|p| p >= sentinel.settings.inode_warn_pct);
                    hot_mounts.insert(m.path.clone(), hot);
                    let every = if hot {
                        sentinel.settings.fast_interval
                    } else {
                        sentinel.settings.interval
                    };
                    next_check.insert(m.path.clone(), now + every.as_secs().max(1) as i64);
                    alerts.extend(sentinel.feed(responding(&m.path, None), false, now));
                }
                Err(e) => {
                    // Reschedule even on failure; otherwise a mount whose
                    // statvfs errors is retried every loop forever.
                    next_check.insert(
                        m.path.clone(),
                        now + sentinel.settings.interval.as_secs().max(1) as i64,
                    );
                    let msg = format!("{e:#}");
                    if msg.contains("not responding") {
                        alerts.extend(sentinel.feed(responding(&m.path, Some(&msg)), false, now));
                    } else {
                        tracing::debug!("skipping {}: {msg}", m.path);
                    }
                }
            }
        }
        // Rescan where it grows (spec RT-7, INT-4): disks filling fast or
        // growing 1 MiB/s or more over the last 20+ s.
        if let Some(r) = rescanner.as_mut() {
            let growing: Vec<String> = mount_list
                .iter()
                .filter(|m| !is_remote(&m.fstype) && attrib::walkable(&m.fstype))
                .filter(|m| {
                    sampler.fast(&m.path)
                        || sampler.rate(&m.path).is_some_and(|r| r >= (1 << 20) as f64)
                })
                .map(|m| m.path.clone())
                .collect();
            r.tick(&growing, now);
            alerts.extend(r.collect(&host, now));
        }
        // Writers per unit: every minute, every 2 s while a disk is past its
        // warning level or filling fast (spec RT-5), so short jobs are seen.
        let hot_any = any_fast || hot_mounts.values().any(|h| *h);
        if now - last_writers >= if hot_any { 2 } else { 60 } {
            writers.sample(now);
            last_writers = now;
        }
        if now - last_probe >= 60 {
            last_probe = now;
            let mut findings = crate::probes::ext4_errors("/sys");
            if let Ok(t) = std::fs::read_to_string("/proc/mdstat") {
                findings.extend(crate::probes::mdstat(&t));
            }
            let mut doubling = Vec::new();
            if let Ok(t) = std::fs::read_to_string("/proc/diskstats") {
                doubling.extend(latency.sample(&t, 50.0, 250.0));
            }
            if let Ok(t) = std::fs::read_to_string("/proc/pressure/io") {
                doubling.extend(crate::probes::psi("io", &t, 30.0, 60.0));
            }
            if let Ok(t) = std::fs::read_to_string("/proc/pressure/memory") {
                doubling.extend(crate::probes::psi("memory", &t, 20.0, 50.0));
            }
            if now - last_smart >= 3600 {
                last_smart = now;
                findings.extend(crate::probes::smart(&disks));
            }
            for f in findings {
                alerts.extend(sentinel.feed(f, false, now));
            }
            for f in doubling {
                alerts.extend(sentinel.feed(f, true, now));
            }
        }
        // Automatic cleanup (spec 4.5): only when the user enabled and
        // approved it, per disk at its start level, never in a dry run.
        // Once per policy: approved folders the sandboxed service cannot change.
        if sentinel.settings.auto.enabled && auto_checked.as_ref() != Some(&sentinel.settings.auto)
        {
            auto_checked = Some(sentinel.settings.auto.clone());
            let ro = crate::auto::unwritable(&sentinel.settings.auto);
            if !ro.is_empty() {
                alerts.push(Alert {
                    severity: Severity::Warning,
                    title: "automatic cleanup cannot change its approved folders".into(),
                    body: format!(
                        "read-only for dux-sentinel: {}. Run `dux auto allow` (or dux setup) to let the service change them.",
                        ro.join(", ")
                    ),
                    key: "auto:readonly".into(),
                    host: host.clone(),
                });
            }
        }
        let auto = &sentinel.settings.auto;
        if auto.enabled && !cfg.dry_run {
            for (mp, pct) in &pcts {
                let due = now - last_auto.get(mp).copied().unwrap_or(0) >= 600;
                if *pct >= auto.start_pct
                    && due
                    && !auto_busy.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    last_auto.insert(mp.clone(), now);
                    let (cfg2, pol, host2, mp2) =
                        (cfg.clone(), auto.clone(), host.clone(), mp.clone());
                    let dir = sentinel.settings.snapshot_dir.clone();
                    let busy = auto_busy.clone();
                    let job = move || {
                        // Always clear `auto_busy`, even if the run panics,
                        // so automatic cleanup is not disabled until restart.
                        struct Reset(std::sync::Arc<std::sync::atomic::AtomicBool>);
                        impl Drop for Reset {
                            fn drop(&mut self) {
                                self.0.store(false, std::sync::atomic::Ordering::SeqCst);
                            }
                        }
                        let _reset = Reset(busy);
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            crate::auto::run_live(&cfg2, &pol, &host2, &mp2, &dir);
                        }));
                    };
                    if once {
                        job();
                    } else if std::thread::Builder::new()
                        .name("dux-auto".into())
                        .spawn(job)
                        .is_err()
                    {
                        auto_busy.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
        }
        if now - last_regrow >= 60 {
            last_regrow = now;
            alerts.extend(crate::auto::regrowth(
                &sentinel.settings.snapshot_dir,
                &host,
                now,
            ));
        }
        if let Some(s) = sched.as_mut() {
            for a in &alerts {
                // Only disk alerts name a mount to walk (not enospc:<unit>...).
                if let Some((kind, mount)) = a.key.split_once(':') {
                    if matches!(kind, "space" | "inodes" | "fill" | "burst" | "spike") {
                        s.note_alert(mount, a.severity);
                    }
                }
            }
            s.poll(now, &used);
            if let Some((mount, reason, tree, changes)) = s.collect(now) {
                let used_now = used.iter().find(|(m, _)| *m == mount).map(|(_, u)| *u);
                if let Some(a) =
                    attrib::attribution_alert(&host, &mount, reason, &tree, &changes, used_now, &{
                        let w = writers.summary(3);
                        if w.is_empty() {
                            writers.recent_summary(3, now)
                        } else {
                            w
                        }
                    })
                {
                    alerts.push(a);
                }
                drop(tree);
                attrib::WalkScheduler::release_memory();
            }
        }
        for d in sentinel.admit(alerts, now) {
            if once || cfg.dry_run {
                let r = notify::send(cfg, &d.alert, d.wall, now);
                if cfg.dry_run {
                    println!(
                        "{}\n  would send to: {:?}{}",
                        notify::plain_text(&d.alert),
                        r.skipped,
                        if d.wall { " (including wall)" } else { "" }
                    );
                }
            } else {
                notify::send_async(cfg, d.alert, d.wall, now);
            }
        }
        if !cfg.dry_run && !once && now - last_status >= 5 {
            last_status = now;
            let alerts: Vec<serde_json::Value> = sentinel
                .active()
                .into_iter()
                .map(|(k, s)| serde_json::json!({"key": k, "severity": s}))
                .collect();
            write_status(
                &sentinel.settings.snapshot_dir,
                &serde_json::json!({
                    "t": now, "started": started, "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION"),
                    "host": host, "check_every": sentinel.settings.interval.as_secs(),
                    "check_every_when_warning": sentinel.settings.fast_interval.as_secs(),
                    "alerts": alerts, "growth_bytes_per_second": rates,
                    "automatic_cleanup": sentinel.settings.auto.enabled,
                }),
            );
        }
        crate::util::systemd_notify("WATCHDOG=1");
        if once {
            return Ok(());
        }
        // Tick every 2 s (RT-1); each disk is judged only when due.
        std::thread::sleep(
            sentinel
                .settings
                .fast_interval
                .min(sentinel.settings.interval)
                .min(SAMPLE_EVERY),
        );
    }
}

/// Run cleanup up to `level`, safest first, stopping once the disk holding
/// /var/log is at or below `target_pct`; report what was done.
#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn at_pct(pct: u64) -> Usage {
        Usage {
            total: 100 * GIB,
            used: pct * GIB,
            avail: (100 - pct) * GIB,
            inodes_total: 1000,
            inodes_used: 10,
            readonly: false,
        }
    }

    #[test]
    fn zero_loop_periods_are_rejected() {
        for key in ["DUX_SENTINEL_FAST_INTERVAL", "DUX_WALK_EVERY"] {
            let mut m = std::collections::HashMap::new();
            m.insert(key.to_string(), "0".to_string());
            assert!(
                Settings::from_config(&crate::notify::NotifyConfig::from_map(m)).is_err(),
                "{key}=0 must be refused (it would busy-loop the daemon)"
            );
        }
    }

    #[test]
    fn a_spike_that_went_back_is_alerted_once() {
        let st = Settings::default();
        let mut s = Sampler::default();
        s.sample("/", &at_pct(70), 100, st.warn_pct);
        s.sample("/", &at_pct(98), 102, st.warn_pct);
        s.sample("/", &at_pct(71), 104, st.warn_pct);
        let p = s.take("/").unwrap();
        assert_eq!(p.pct, 98.0);
        let a = s
            .spike_alert(
                "/",
                &p,
                &at_pct(71),
                Level::Ok,
                &st,
                "h",
                "backup wrote 27 GiB",
                110,
            )
            .expect("spike alerted");
        assert_eq!(a.severity, Severity::Critical);
        assert_eq!(a.key, "spike:/");
        assert!(
            a.body.contains("27 GiB was written and freed") && a.body.contains("backup"),
            "{}",
            a.body
        );
        // once per 10 minutes
        s.sample("/", &at_pct(99), 120, st.warn_pct);
        let p = s.take("/").unwrap();
        assert!(s
            .spike_alert("/", &p, &at_pct(70), Level::Ok, &st, "h", "", 130)
            .is_none());
        assert!(s
            .spike_alert("/", &p, &at_pct(70), Level::Ok, &st, "h", "", 800)
            .is_some());
    }

    #[test]
    fn no_spike_when_still_high_or_already_alerted() {
        let st = Settings::default();
        let mut s = Sampler::default();
        s.sample("/", &at_pct(97), 100, st.warn_pct);
        let p = s.take("/").unwrap();
        // still critical now: the normal level alert covers it
        assert!(s
            .spike_alert("/", &p, &at_pct(96), Level::Ok, &st, "h", "", 104)
            .is_none());
        // a critical alert is already active
        assert!(s
            .spike_alert("/", &p, &at_pct(80), Level::Critical, &st, "h", "", 104)
            .is_none());
        // never reached a level
        s.sample("/", &at_pct(60), 100, st.warn_pct);
        let p = s.take("/").unwrap();
        assert!(s
            .spike_alert("/", &p, &at_pct(50), Level::Ok, &st, "h", "", 104)
            .is_none());
    }

    #[test]
    fn fast_fill_is_seen_from_samples() {
        let mut s = Sampler::default();
        // +1 GiB every 2 s with 30 GiB free: full in about a minute
        for i in 0..5u64 {
            s.sample("/", &at_pct(60 + i), 100 + 2 * i as i64, 85.0);
        }
        assert!(s.fast("/"));
        let mut slow = Sampler::default();
        slow.sample("/", &at_pct(60), 100, 85.0);
        slow.sample("/", &at_pct(60), 110, 85.0);
        assert!(!slow.fast("/"));
    }

    fn mount(p: &str) -> Mount {
        Mount {
            path: p.into(),
            fstype: "ext4".into(),
            device: "/dev/sda1".into(),
            dev_id: "8:1".into(),
        }
    }

    fn usage(total_gib: u64, used_gib: f64) -> Usage {
        let total = total_gib * GIB;
        let used = (used_gib * GIB as f64) as u64;
        Usage {
            total,
            used,
            avail: total - used,
            inodes_total: 1000,
            inodes_used: 100,
            readonly: false,
        }
    }

    fn sent(s: &mut Sentinel, m: &Mount, u: &Usage, now: i64) -> Vec<(Severity, String)> {
        let a = s.observe(m, u, now);
        s.admit(a, now)
            .into_iter()
            .map(|d| (d.alert.severity, d.alert.key))
            .collect()
    }

    #[test]
    fn mountinfo_skips_pseudo_and_dedupes_bind_mounts() {
        let text = "\
22 1 252:0 / / rw,relatime shared:1 - ext4 /dev/mapper/vg-root rw\n\
23 22 0:21 / /proc rw - proc proc rw\n\
24 22 0:5 / /dev rw - devtmpfs udev rw\n\
25 22 0:30 / /run rw - tmpfs tmpfs rw\n\
26 22 0:31 / /run/user/0 rw - tmpfs tmpfs rw\n\
27 22 7:0 / /snap/core/1 ro - squashfs /dev/loop0 ro\n\
28 22 252:0 /srv /mnt/srv\\040copy rw - ext4 /dev/mapper/vg-root rw\n\
29 22 8:1 / /boot rw - ext4 /dev/sda1 rw\n\
30 22 0:50 / /mnt/nas rw - nfs4 nas:/export rw\n";
        let ms = parse_mountinfo(text);
        let paths: Vec<&str> = ms.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(paths, vec!["/", "/run", "/boot", "/mnt/nas"]);
        assert_eq!(unescape_mount("/mnt/srv\\040copy"), "/mnt/srv copy");
    }

    #[test]
    fn used_pct_matches_df() {
        // df: 142G used, 35G avail -> 81%
        let u = Usage {
            total: 185 * GIB,
            used: 142 * GIB,
            avail: 35 * GIB,
            inodes_total: 0,
            inodes_used: 0,
            readonly: false,
        };
        assert!((u.used_pct() - 80.2).abs() < 0.1);
        assert_eq!(u.inode_pct(), None);
    }

    #[test]
    fn parse_sizes() {
        assert_eq!(parse_bytes("5G").unwrap(), 5 * GIB);
        assert_eq!(parse_bytes("500MiB").unwrap(), 500 << 20);
        assert_eq!(parse_bytes("1024").unwrap(), 1024);
        assert_eq!(parse_bytes("1.5k").unwrap(), 1536);
        assert!(parse_bytes("5Q").is_err());
    }

    #[test]
    fn space_alerts_escalate_repeat_and_recover_with_hysteresis() {
        // Growth checks off: this test jumps usage between samples on purpose.
        let st = Settings {
            min_fs_bytes: u64::MAX,
            ..Settings::default()
        };
        let mut s = Sentinel::new(st, "h".into());
        let m = mount("/");
        let one = |s: &mut Sentinel, pct: f64, t: i64| sent(s, &m, &usage(100, pct), t);
        assert!(one(&mut s, 50.0, 0).is_empty());
        assert_eq!(
            one(&mut s, 86.0, 2),
            vec![(Severity::Warning, "space:/".into())]
        );
        assert!(one(&mut s, 87.0, 4).is_empty());
        // Five points worse, but within the 1-hour minimum gap: quiet.
        assert!(one(&mut s, 91.1, 6).is_empty());
        // Only two points worse after an hour: still quiet (spec MON-10).
        assert!(one(&mut s, 88.5, 3700).is_empty());
        assert_eq!(
            one(&mut s, 91.5, 3702).len(),
            1,
            "five points worse and past the minimum gap"
        );
        // Escalates to critical immediately.
        assert_eq!(
            one(&mut s, 96.0, 312),
            vec![(Severity::Critical, "space:/".into())]
        );
        assert!(one(&mut s, 96.0, 600).is_empty());
        assert!(
            one(&mut s, 96.0, 312 + 7200).is_empty(),
            "no reminders by default"
        );
        // 93% is inside the 3-point band below 95: still critical.
        assert!(one(&mut s, 93.0, 1300).is_empty());
        // 91% starts the 2-minute step-down hold; bouncing back up is silent.
        assert!(one(&mut s, 91.0, 1302).is_empty());
        assert!(one(&mut s, 96.0, 1350).is_empty(), "no flapping alert");
        assert!(one(&mut s, 91.0, 1400).is_empty());
        assert_eq!(
            one(&mut s, 91.0, 1521),
            vec![(Severity::Warning, "space:/".into())],
            "eased after holding 2 min"
        );
        assert!(one(&mut s, 83.0, 1523).is_empty());
        assert!(
            one(&mut s, 80.0, 1525).is_empty(),
            "recovery waits for the hold too"
        );
        assert_eq!(
            one(&mut s, 80.0, 1700),
            vec![(Severity::Recovered, "space:/".into())]
        );
        assert!(one(&mut s, 80.0, 1702).is_empty());
    }

    #[test]
    fn fill_and_burst_need_history_then_fire() {
        let st = Settings {
            fill_alerts: true,
            burst_alerts: true,
            ..Settings::default()
        };
        let mut s = Sentinel::new(st, "h".into());
        let m = mount("/data");
        // 1000 GiB disk, 50% used, growing 6 GiB per 2 minutes = 180 GiB/h.
        let mut used = 500.0;
        let mut keys = Vec::new();
        for t in (0..=320).step_by(2) {
            keys.extend(sent(&mut s, &m, &usage(1000, used), t));
            used += 0.1;
        }
        // 500 GiB free at 180 GiB/h is under 3 h: fill warning, plus a burst (6 GiB > 5 GiB).
        assert!(
            keys.contains(&(Severity::Warning, "fill:/data".into())),
            "{keys:?}"
        );
        assert!(
            keys.contains(&(Severity::Warning, "burst:/data".into())),
            "{keys:?}"
        );
        assert!(!keys.iter().any(|(_, k)| k.starts_with("space:")));
    }

    #[test]
    fn fill_goes_critical_when_close() {
        let st = Settings {
            fill_alerts: true,
            ..Settings::default()
        };
        let mut s = Sentinel::new(st, "h".into());
        let m = mount("/");
        // 100 GiB disk at 70%: 30 GiB free, growing 0.1 GiB per 2 s = 180 GiB/h -> minutes.
        let mut out = Vec::new();
        let mut used = 70.0;
        for t in (0..=62).step_by(2) {
            out.extend(sent(&mut s, &m, &usage(100, used), t));
            used += 0.1;
        }
        assert!(
            !out.iter().any(|(_, k)| k.starts_with("fill:")),
            "one minute of history is not enough: {out:?}"
        );
        for t in (64..=184).step_by(2) {
            out.extend(sent(&mut s, &m, &usage(100, used), t));
            used += 0.1;
        }
        assert!(
            out.contains(&(Severity::Critical, "fill:/".into())),
            "{out:?}"
        );
    }

    #[test]
    fn remote_fstypes() {
        assert!(is_remote("fuse.sshfs") && is_remote("nfs4") && is_remote("cifs"));
        assert!(!is_remote("ext4") && !is_remote("xfs") && !is_remote("tmpfs"));
    }

    #[test]
    fn mount_skips_use_path_boundaries() {
        assert!(under("/proc", "/proc") && under("/proc/fs/nfsd", "/proc"));
        assert!(!under("/processing", "/proc"));
        assert!(!under("/sysbackup", "/sys"));
        assert!(under("/var/log", "/var") && !under("/var/log", "/var/l"));
    }

    #[test]
    fn wall_only_for_a_critically_full_disk_never_for_projections() {
        // Defaults: fill and burst alerts are off entirely.
        let mut s = Sentinel::new(Settings::default(), "h".into());
        let m = mount("/");
        let mut out = Vec::new();
        let mut used = 70.0;
        for t in (0..=400).step_by(2) {
            out.extend(
                {
                    let a = s.observe(&m, &usage(100, used), t);
                    s.admit(a, t)
                }
                .into_iter()
                .map(|d| (d.alert.key, d.wall)),
            );
            used += 0.02;
        }
        assert!(
            !out.iter()
                .any(|(k, _)| k.starts_with("fill:") || k.starts_with("burst:")),
            "{out:?}"
        );
        // 95% critical: alert, but no broadcast below 97%.
        let d = {
            let a = s.observe(&m, &usage(100, 95.5), 500);
            s.admit(a, 500)
        };
        assert!(d.iter().any(|x| x.alert.key == "space:/"
            && x.alert.severity == Severity::Critical
            && !x.wall));
        // 97%+: broadcast.
        let d = {
            let a = s.observe(&m, &usage(100, 98.0), 1500);
            s.admit(a, 1500)
        };
        assert!(
            d.iter().any(|x| x.alert.key == "space:/" && x.wall),
            "{d:?}"
        );
    }

    #[test]
    fn readonly_transition_is_critical_once() {
        let mut s = Sentinel::new(Settings::default(), "h".into());
        let m = mount("/");
        let mut u = usage(100, 10.0);
        assert!(sent(&mut s, &m, &u, 0).is_empty());
        u.readonly = true;
        assert_eq!(
            sent(&mut s, &m, &u, 2),
            vec![(Severity::Critical, "readonly:/".into())]
        );
        assert!(sent(&mut s, &m, &u, 4).is_empty());
        u.readonly = false;
        assert!(
            sent(&mut s, &m, &u, 6).is_empty(),
            "recovery waits for the hold"
        );
        assert_eq!(
            sent(&mut s, &m, &u, 130),
            vec![(Severity::Recovered, "readonly:/".into())]
        );
        // A filesystem mounted read-only from the start never alerts.
        let mut s = Sentinel::new(Settings::default(), "h".into());
        u.readonly = true;
        assert!(sent(&mut s, &m, &u, 0).is_empty());
    }

    #[test]
    fn wall_is_rate_limited_per_mount_and_per_hour() {
        let mut s = Sentinel::new(Settings::default(), "h".into());
        let crit = |k: &str| Alert {
            severity: Severity::Critical,
            title: "t".into(),
            body: String::new(),
            key: k.into(),
            host: "h".into(),
        };
        let elig = |s: &mut Sentinel, k: &str| {
            s.wall_eligible.insert(k.to_string());
        };
        elig(&mut s, "space:/");
        let d = s.admit(vec![crit("space:/")], 0);
        assert!(d[0].wall);
        // Same mount within 30 min: alert goes out, wall does not.
        let d = s.admit(vec![crit("fill:/")], 600);
        assert!(!d[0].wall);
        elig(&mut s, "space:/");
        assert!(s.admit(vec![crit("space:/")], 1800)[0].wall);
        // Hourly cap of 4 walls across mounts.
        elig(&mut s, "space:/a");
        assert!(s.admit(vec![crit("space:/a")], 1801)[0].wall);
        elig(&mut s, "space:/b");
        assert!(s.admit(vec![crit("space:/b")], 1802)[0].wall);
        assert!(
            !s.admit(vec![crit("space:/c")], 1803)[0].wall,
            "fifth wall within an hour"
        );
        // Warnings never trigger wall.
        let w = Alert {
            severity: Severity::Warning,
            ..crit("space:/e")
        };
        assert!(!s.admit(vec![w], 9000)[0].wall);
    }

    #[test]
    fn hourly_cap_holds_back_warnings_but_never_criticals() {
        let st = Settings {
            max_alerts_per_hour: 2,
            ..Settings::default()
        };
        let mut s = Sentinel::new(st, "h".into());
        let a = |sev, k: &str| Alert {
            severity: sev,
            title: "t".into(),
            body: String::new(),
            key: k.into(),
            host: "h".into(),
        };
        let d = s.admit(
            vec![
                a(Severity::Warning, "x:1"),
                a(Severity::Warning, "x:2"),
                a(Severity::Warning, "x:3"),
            ],
            0,
        );
        assert_eq!(d.len(), 2);
        let d = s.admit(vec![a(Severity::Critical, "x:4")], 1);
        assert_eq!(d.len(), 1);
        assert!(d[0]
            .alert
            .body
            .contains("1 lower-priority alerts were held back"));
    }

    #[test]
    fn settings_from_config_validate() {
        let mut c = NotifyConfig::default();
        c.raw.insert("DUX_WARN_PCT".into(), "80%".into());
        c.raw.insert("DUX_BURST".into(), "2G".into());
        c.raw.insert("DUX_WALL_MIN_GAP".into(), "10m".into());
        c.raw.insert("DUX_MOUNTS".into(), "/, /var".into());
        let s = Settings::from_config(&c).unwrap();
        assert_eq!(s.warn_pct, 80.0);
        assert_eq!(s.burst_bytes, 2 * GIB);
        assert_eq!(s.wall_min_gap, Duration::from_secs(600));
        assert_eq!(s.only_mounts, vec!["/", "/var"]);
        c.raw.insert("DUX_WARN_PCT".into(), "99".into());
        assert!(
            Settings::from_config(&c).is_err(),
            "warn above crit must be rejected"
        );
    }

    #[test]
    fn statvfs_on_root_works() {
        let u = statvfs("/").unwrap();
        assert!(u.total > 0 && u.used <= u.total);
    }

    #[test]
    fn a_tmpfs_is_named_as_memory_and_its_contents_listed() {
        let m = |path: &str, fstype: &str| Mount {
            path: path.into(),
            fstype: fstype.into(),
            device: "tmpfs".into(),
            dev_id: "0:1".into(),
        };
        assert_eq!(
            mount_name(&m("/dev/shm", "tmpfs")),
            "/dev/shm (shared memory, tmpfs in RAM)"
        );
        assert_eq!(mount_name(&m("/var", "ext4")), "/var");
        let d = std::env::temp_dir().join(format!("dux-tmpfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("go-cache")).unwrap();
        std::fs::write(d.join("go-cache/a"), vec![1u8; 3 << 20]).unwrap();
        std::fs::write(d.join("seg"), vec![1u8; 2 << 20]).unwrap();
        // A deleted file still open: counted as held, its holder named.
        let held = d.join("gone");
        std::fs::write(&held, vec![1u8; 80 << 20]).unwrap();
        let f = std::fs::File::open(&held).unwrap();
        std::fs::remove_file(&held).unwrap();
        let root = d.to_string_lossy().into_owned();
        let text = tmpfs_contents(&root, 90 << 20, 5);
        assert!(text.contains("go-cache/ 3"), "{text}");
        assert!(text.contains("seg 2"), "{text}");
        assert!(text.contains("held by deleted files"), "{text}");
        assert!(
            text.contains(&format!("(pid {})", std::process::id())),
            "{text}"
        );
        drop(f);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
