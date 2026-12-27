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
    /// Pools, RAID, quotas, thin pools, network shares (`[storage]`).
    pub storage: crate::storage::Config,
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
            storage: crate::storage::Config::default(),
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
                Some(v) => {
                    let n = crate::util::parse_duration(&v).with_context(|| format!("{k}={v}"))?;
                    anyhow::ensure!(
                        n <= crate::config::MAX_DURATION_SECS,
                        "{k}={v} is longer than a year"
                    );
                    Ok(Duration::from_secs(n as u64))
                }
                None => Ok(d),
            }
        };
        // Range-checked (spec CFG-3): a negative, NaN or huge value is an
        // error naming the setting, never silently cast.
        let num = |k: &str, d: f64| -> Result<f64> {
            match get(k) {
                Some(v) => crate::config::check_number(k, &v)
                    .map_err(|why| anyhow::anyhow!("{k}={v}: {why}")),
                None => Ok(d),
            }
        };
        num("DUX_NOTIFY_TIMEOUT", 10.0)?;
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
        s.walk_threads = num("DUX_WALK_THREADS", s.walk_threads as f64)? as usize;
        s.auto = crate::auto::Policy::from_raw(&get)?;
        s.storage = crate::storage::Config::from_raw(&get)?;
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
        // Growth needs a minute of history inside the window.
        anyhow::ensure!(
            s.window >= Duration::from_secs(60),
            "DUX_BURST_WINDOW must be at least 1m"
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
        p if p.starts_with("/run/user/") => "user runtime files",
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
    deleted_holders_in(std::path::Path::new("/proc"), path, n)
}

/// `deleted_holders` over a given /proc; stops after 5 s with what it found.
fn deleted_holders_in(proc_root: &std::path::Path, path: &str, n: usize) -> Vec<String> {
    let prefix = format!("{}/", path.trim_end_matches('/'));
    let mut found: Vec<(usize, String)> = Vec::new();
    let start = std::time::Instant::now();
    for e in std::fs::read_dir(proc_root).into_iter().flatten().flatten() {
        if start.elapsed() >= Duration::from_secs(5) {
            break;
        }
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
        // Every tmpfs of the host, not those of containers (spec MON-11).
        if crate::storage::is_memory_fs(&fstype)
            && !crate::storage::watch_memory_fs(&path, lf.get(5).copied().unwrap_or(""))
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

/// Write the status report atomically and durably (fsync, rename).
fn write_status(dir: &std::path::Path, v: &serde_json::Value) -> Result<()> {
    crate::util::write_atomic(&dir.join(STATUS_FILE), v.to_string().as_bytes())
}

/// How old a status report is, in seconds. When it was written in this
/// boot, the monotonic clock is used, so a wall clock step (NTP, a manual
/// date) neither hides a stopped sentinel nor makes a running one look dead.
/// Readers (`/api/v1/health`, `/metrics`) should use this.
pub fn status_age(v: &serde_json::Value, wall_now: i64) -> i64 {
    let same_boot = v["boot_id"]
        .as_str()
        .is_some_and(|b| !b.is_empty() && b == crate::util::boot_id());
    match v["mono"].as_i64() {
        Some(m) if same_boot => crate::util::mono_secs() - m,
        _ => wall_now - v["t"].as_i64().unwrap_or(0),
    }
}

/// A status report older than this means the sentinel stopped (two missed
/// minutes plus the slowest check).
pub const STATUS_STALE_SECS: i64 = 180;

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

/// Usage checks allowed to hang at once (each holds one thread).
pub const MAX_HUNG_STATVFS: usize = 8;

/// Filesystem usage, but never blocking for more than 3 seconds: a dead NFS
/// or CIFS server makes statvfs hang forever, and one hung mount must not stop
/// alerts for every other disk.
pub fn statvfs(path: &str) -> Result<Usage> {
    statvfs_within(path, std::time::Duration::from_secs(3))
}

pub fn statvfs_within(path: &str, limit: std::time::Duration) -> Result<Usage> {
    // A concurrent check of the same mount (the UI and its scan thread
    // ask at once): wait for it rather than fail, or that disk would drop
    // out of the caller's list. A check older than `limit` means the mount
    // hangs.
    loop {
        let mut flight = STATVFS_IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, start)) = flight.iter().find(|(p, _)| p == path) {
            if start.elapsed() >= limit {
                anyhow::bail!("{path} is not responding (an earlier check is still waiting; a network filesystem may be down)");
            }
            drop(flight);
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }
        // Each hung check holds a thread; never hold more than a few, so
        // dead network mounts cannot use up the unit's TasksMax.
        if flight.len() >= MAX_HUNG_STATVFS {
            anyhow::bail!("{path} is not checked: {} other usage checks are not responding (network filesystems may be down)", flight.len());
        }
        flight.push((path.to_string(), std::time::Instant::now()));
        break;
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

    /// Forget a mount that is gone.
    pub fn forget(&mut self, path: &str) {
        self.peaks.remove(path);
        self.recent.remove(path);
        self.spike_sent.remove(&format!("spike:{path}"));
    }

    /// Whether any state is kept for `path` (tests).
    #[cfg(test)]
    fn knows(&self, path: &str) -> bool {
        self.peaks.contains_key(path)
            || self.recent.contains_key(path)
            || self.spike_sent.contains_key(&format!("spike:{path}"))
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
    /// Critical alerts sent in the last hour (their own, higher cap).
    crit_sent: VecDeque<i64>,
    crit_suppressed: usize,
    /// Alert state changed since it was last saved.
    dirty: bool,
}

/// Critical alerts per hour at most (all mounts and probes together), or
/// `max_alerts_per_hour` when that is higher. Criticals are exempt from the
/// normal cap, but a flapping disk or a flood of probe findings must still
/// not page someone hundreds of times an hour.
pub const CRITICAL_MAX_PER_HOUR: usize = 100;

/// Where the alert state is kept between restarts (in the state folder).
pub const ALERT_STATE_FILE: &str = "alert-state.json";

/// Alert keys that belong to one mount (`kind:<mount path>`).
const MOUNT_KINDS: [&str; 7] = [
    "space",
    "inodes",
    "fill",
    "burst",
    "readonly",
    "unresponsive",
    "spike",
];

fn level_name(l: Level) -> &'static str {
    match l {
        Level::Ok => "ok",
        Level::Warning => "warning",
        Level::Critical => "critical",
    }
}

fn level_from(s: &str) -> Option<Level> {
    match s {
        "ok" => Some(Level::Ok),
        "warning" => Some(Level::Warning),
        "critical" => Some(Level::Critical),
        _ => None,
    }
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
            crit_sent: VecDeque::new(),
            crit_suppressed: 0,
            dirty: false,
        }
    }

    /// Forget everything about a mount that is gone (spec MON-1: only real,
    /// mounted filesystems): its history and its alert conditions, so a
    /// stale alert does not stay active in status.json and /metrics.
    pub fn forget_mount(&mut self, path: &str) {
        self.history.remove(path);
        self.was_readonly.remove(path);
        self.last_wall.remove(path);
        let mine = |k: &str| {
            k.split_once(':')
                .is_some_and(|(kind, p)| p == path && MOUNT_KINDS.contains(&kind))
        };
        let before = self.conds.len();
        self.conds.retain(|k, _| !mine(k));
        self.past_wall.retain(|k| !mine(k));
        self.wall_eligible.retain(|k| !mine(k));
        if self.conds.len() != before {
            self.dirty = true;
        }
    }

    /// Mount paths named by alert conditions (`space:/data` ...).
    pub fn mount_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .conds
            .keys()
            .filter_map(|k| k.split_once(':'))
            .filter(|(kind, _)| MOUNT_KINDS.contains(kind))
            .map(|(_, p)| p.to_string())
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Mounts this sentinel keeps any per-mount state for (tests).
    #[cfg(test)]
    fn knows_mount(&self, path: &str) -> bool {
        self.history.contains_key(path)
            || self.was_readonly.contains_key(path)
            || self.last_wall.contains_key(path)
            || self
                .conds
                .keys()
                .any(|k| k.split_once(':').is_some_and(|(_, p)| p == path))
    }

    /// Save the alert state, so a restart does not send every active alert
    /// again (spec MON-10). Times are stored as wall time: the monotonic
    /// clock starts again at each boot.
    pub fn save_state(&mut self, dir: &std::path::Path, mono: i64, wall: i64) -> Result<()> {
        let to_wall = |t: i64| wall - (mono - t).max(0);
        let conds: serde_json::Map<String, serde_json::Value> = self
            .conds
            .iter()
            .map(|(k, c)| {
                (
                    k.clone(),
                    serde_json::json!({
                        "level": level_name(c.level),
                        "last_sent": to_wall(c.last_sent),
                        "last_value": if c.last_value.is_finite() { c.last_value } else { 0.0 },
                    }),
                )
            })
            .collect();
        let v = serde_json::json!({
            "version": 1,
            "t": wall,
            "conds": conds,
            "sent": self.sent.iter().map(|t| to_wall(*t)).collect::<Vec<_>>(),
            "crit_sent": self.crit_sent.iter().map(|t| to_wall(*t)).collect::<Vec<_>>(),
            "walls": self.walls.iter().map(|t| to_wall(*t)).collect::<Vec<_>>(),
            "last_wall": self.last_wall.iter().map(|(k, t)| (k.clone(), serde_json::json!(to_wall(*t)))).collect::<serde_json::Map<_, _>>(),
            "past_wall": self.past_wall.iter().collect::<Vec<_>>(),
        });
        crate::util::write_atomic(&dir.join(ALERT_STATE_FILE), v.to_string().as_bytes())?;
        self.dirty = false;
        Ok(())
    }

    /// Load the saved alert state. A missing file is a fresh start; a
    /// damaged one is logged and ignored. Returns the conditions loaded.
    pub fn load_state(&mut self, dir: &std::path::Path, mono: i64, wall: i64) -> usize {
        let p = dir.join(ALERT_STATE_FILE);
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
            Err(e) => {
                tracing::warn!("alert state not loaded from {}: {e}", p.display());
                return 0;
            }
        };
        let v: serde_json::Value = match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(v) if v["version"].as_i64() == Some(1) && v["conds"].is_object() => v,
            _ => {
                tracing::warn!(
                    "alert state in {} is damaged; starting fresh (active alerts may be sent again)",
                    p.display()
                );
                return 0;
            }
        };
        // Never in the future: a clock that went back counts as "just now".
        let from_wall = |w: i64| mono - (wall - w).max(0);
        let recent = |key: &str| -> VecDeque<i64> {
            let mut d: VecDeque<i64> = v[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_i64())
                .map(from_wall)
                .filter(|t| mono - t < 3600)
                .collect();
            d.make_contiguous().sort_unstable();
            d
        };
        self.sent = recent("sent");
        self.crit_sent = recent("crit_sent");
        self.walls = recent("walls");
        if let Some(m) = v["last_wall"].as_object() {
            for (k, t) in m {
                if let Some(t) = t.as_i64() {
                    self.last_wall.insert(k.clone(), from_wall(t));
                }
            }
        }
        if let Some(a) = v["past_wall"].as_array() {
            self.past_wall
                .extend(a.iter().filter_map(|x| x.as_str().map(str::to_string)));
        }
        let mut n = 0;
        for (k, c) in v["conds"].as_object().into_iter().flatten() {
            let (Some(level), Some(sent), Some(value)) = (
                c["level"].as_str().and_then(level_from),
                c["last_sent"].as_i64(),
                c["last_value"].as_f64(),
            ) else {
                continue;
            };
            self.conds.insert(
                k.clone(),
                CondState {
                    level,
                    last_sent: from_wall(sent),
                    last_value: value,
                    lower_since: None,
                },
            );
            n += 1;
        }
        n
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
        let a = self.judge_inner(key, level, value, worse, title, body, now);
        if a.is_some() {
            self.dirty = true;
        }
        a
    }

    #[allow(clippy::too_many_arguments)]
    fn judge_inner(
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

    /// Alert keys with one of `prefixes` held above Ok.
    pub fn held_keys(&self, prefixes: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = self
            .conds
            .iter()
            .filter(|(k, c)| c.level != Level::Ok && prefixes.iter().any(|p| k.starts_with(p)))
            .map(|(k, _)| k.clone())
            .collect();
        v.sort();
        v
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
        if let Some(a) = self.judge(
            key,
            lvl,
            pct,
            Worse::Points(self.settings.worsen_pct),
            title,
            size_line.clone(),
            now,
        ) {
            // A tmpfs alert says what fills it (spec MON-11): the caller adds
            // that off the main loop (`needs_contents`, `tmpfs_contents`).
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
        while self.crit_sent.front().is_some_and(|&t| now - t >= 3600) {
            self.crit_sent.pop_front();
        }
        let crit_cap = CRITICAL_MAX_PER_HOUR.max(self.settings.max_alerts_per_hour);
        let mut out = Vec::new();
        for mut a in alerts {
            // Criticals have their own, higher cap; others the normal one.
            if a.severity == Severity::Critical {
                if self.crit_sent.len() >= crit_cap {
                    self.crit_suppressed += 1;
                    continue;
                }
            } else if self.sent.len() >= self.settings.max_alerts_per_hour {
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
            if self.crit_suppressed > 0 {
                a.body.push_str(&format!(
                    "\n({} critical alerts were held back by the hourly limit)",
                    self.crit_suppressed
                ));
                self.crit_suppressed = 0;
            }
            self.dirty = true;
            if a.severity == Severity::Critical {
                self.crit_sent.push_back(now);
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
/// Alert keys of the storage checks (`storage::findings`).
const STORAGE_KEYS: &[&str] = &[
    "zpool:",
    "btrfs:",
    "hwraid:",
    "thinpool:",
    "quota:",
    "ramfs:",
];

/// Recoveries for held storage alerts whose pool, volume, quota or mount is
/// no longer reported: after two storage reports in a row without it (one
/// report may miss it when a tool times out).
fn storage_gone(
    held: &[String],
    findings: &[crate::probes::Finding],
    missing: &mut HashMap<String, u8>,
) -> Vec<crate::probes::Finding> {
    let seen: std::collections::HashSet<&str> = findings.iter().map(|f| f.key.as_str()).collect();
    missing.retain(|k, _| held.contains(k) && !seen.contains(k.as_str()));
    let mut out = Vec::new();
    for k in held.iter().filter(|k| !seen.contains(k.as_str())) {
        let n = missing.entry(k.clone()).or_insert(0);
        *n += 1;
        if *n >= 2 {
            missing.remove(k);
            out.push(crate::probes::Finding {
                key: k.clone(),
                level: Level::Ok,
                value: 0.0,
                title: format!("{k} is no longer reported"),
                body: "The storage check no longer finds it (removed, unmounted or its tool is gone); the alert is cleared.".into(),
            });
        }
    }
    out
}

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

pub type MountsFn = Box<dyn FnMut(&Settings) -> Result<Vec<Mount>>>;
pub type StatvfsFn = Box<dyn FnMut(&str) -> Result<Usage>>;
pub type DeliverFn = Box<dyn FnMut(&NotifyConfig, Decision, i64)>;

/// What the daemon touches outside itself. `Hooks::system` is the real
/// machine; tests give their own mounts, usage and delivery.
pub struct Hooks {
    pub mounts: MountsFn,
    pub statvfs: StatvfsFn,
    /// Hand one admitted alert to the channels: (config, decision, wall time).
    pub deliver: DeliverFn,
    /// Read the host's journal, /proc, /sys, cgroups and SMART.
    pub host_probes: bool,
}

impl Hooks {
    pub fn system(once: bool) -> Hooks {
        Hooks {
            mounts: Box::new(mounts),
            statvfs: Box::new(statvfs),
            deliver: Box::new(move |cfg, d, wall| {
                if once || cfg.dry_run {
                    let r = notify::send(cfg, &d.alert, d.wall, wall);
                    if cfg.dry_run {
                        println!(
                            "{}\n  would send to: {:?}{}",
                            notify::plain_text(&d.alert),
                            r.skipped,
                            if d.wall { " (including wall)" } else { "" }
                        );
                    }
                } else {
                    notify::send_async(cfg, d.alert, d.wall, wall);
                }
            }),
            host_probes: true,
        }
    }
}

/// The sentinel's main loop state. `tick` does one round; `run` calls it
/// every 2 s. Every schedule uses the monotonic clock (`mono`); wall time is
/// only for what people read and what is stored across restarts.
pub struct Daemon {
    hooks: Hooks,
    once: bool,
    base_cfg: NotifyConfig,
    cfg: NotifyConfig,
    watch: Vec<std::path::PathBuf>,
    stamp: Vec<(std::path::PathBuf, Option<std::time::SystemTime>, u64)>,
    host: String,
    pub sentinel: Sentinel,
    mount_list: Vec<Mount>,
    sched: Option<crate::attrib::WalkScheduler>,
    writers: crate::attrib::Writers,
    sampler: Sampler,
    hot_mounts: HashMap<String, bool>,
    journal_rx: Option<std::sync::mpsc::Receiver<crate::journal::Event>>,
    rescanner: Option<crate::rescan::Rescanner>,
    limiter: crate::journal::Limiter,
    last_status: i64,
    last_writers: i64,
    last_probe: i64,
    last_smart: i64,
    last_regrow: i64,
    last_mount_refresh: i64,
    next_check: HashMap<String, i64>,
    latency: crate::probes::Latency,
    disks: Vec<String>,
    last_auto: HashMap<String, i64>,
    auto_busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
    auto_checked: Option<crate::auto::Policy>,
    /// Growth per mount over at least a minute, for /metrics.
    rate_prev: HashMap<String, (i64, u64)>,
    rates: HashMap<String, f64>,
    started: i64,
    smart: crate::util::Worker<Vec<crate::probes::Finding>>,
    /// Storage probes (pools, RAID, quotas, thin pools) every few minutes.
    storage: crate::util::Worker<Vec<crate::probes::Finding>>,
    /// Storage alerts held while their pool, volume or quota was missing
    /// from the last report(s): cleared after two reports in a row.
    storage_missing: HashMap<String, u8>,
    last_storage: i64,
    /// Slow work off the main loop; its results are alerts ready to send
    /// (tmpfs contents added, attribution, regrowth).
    slow: crate::util::Worker<Vec<Alert>>,
    /// The last status write failed (logged once until it works again).
    status_failing: bool,
    state_failing: bool,
    last_pet: std::time::Instant,
    boot_id: String,
}

/// How often status.json is rewritten.
pub const STATUS_EVERY: i64 = 5;

impl Daemon {
    /// Set up from the loaded config. `mono`/`wall`: the clocks now.
    pub fn new(
        cfg: &NotifyConfig,
        settings: Settings,
        once: bool,
        mut hooks: Hooks,
        mono: i64,
        wall: i64,
    ) -> Result<Daemon> {
        use crate::attrib::WalkScheduler;
        let host = if hooks.host_probes {
            hostname()
        } else {
            "test-host".to_string()
        };
        let mount_list = (hooks.mounts)(&settings)?;
        let sched = (settings.walk && !once && !cfg.dry_run).then(|| {
            let mut s = WalkScheduler::new(
                settings.walk_every.as_secs() as i64,
                settings.walk_min_gap.as_secs() as i64,
                settings.walk_trigger_bytes,
                settings.walk_threads,
                Some(settings.snapshot_dir.clone()),
            );
            s.load_snapshots_async(&walk_mounts(&mount_list));
            s
        });
        // Rescan where it grows (spec RT-7): only where walks are on.
        let rescanner = (sched.is_some() && hooks.host_probes)
            .then(|| crate::rescan::Rescanner::new(settings.snapshot_dir.clone()));
        let journal_rx = (!once && hooks.host_probes).then(crate::journal::follow);
        let disks = if hooks.host_probes {
            crate::probes::physical_disks()
        } else {
            Vec::new()
        };
        let persist = !once && !cfg.dry_run;
        let mut sentinel = Sentinel::new(settings, host.clone());
        if persist {
            let n = sentinel.load_state(&sentinel.settings.snapshot_dir.clone(), mono, wall);
            if n > 0 {
                tracing::info!(conditions = n, "alert state restored");
            }
        }
        let mut d = Daemon {
            hooks,
            once,
            base_cfg: cfg.clone(),
            cfg: cfg.clone(),
            watch: cfg.loaded.files.clone(),
            stamp: crate::config::stamp(&cfg.loaded.files),
            host,
            sentinel,
            mount_list,
            sched,
            writers: Default::default(),
            sampler: Sampler::default(),
            hot_mounts: HashMap::new(),
            journal_rx,
            rescanner,
            limiter: Default::default(),
            last_status: 0,
            last_writers: 0,
            last_probe: 0,
            last_smart: 0,
            last_regrow: 0,
            last_mount_refresh: mono,
            next_check: HashMap::new(),
            latency: Default::default(),
            disks,
            last_auto: HashMap::new(),
            auto_busy: Default::default(),
            auto_checked: None,
            rate_prev: HashMap::new(),
            rates: HashMap::new(),
            started: wall,
            smart: crate::util::Worker::new("dux-smart", 1),
            storage: crate::util::Worker::new("dux-storage", 1),
            storage_missing: HashMap::new(),
            last_storage: i64::MIN / 2,
            slow: crate::util::Worker::new("dux-slow", 32),
            status_failing: false,
            state_failing: false,
            last_pet: std::time::Instant::now(),
            boot_id: crate::util::boot_id(),
        };
        // Restored conditions of mounts that are gone now.
        let live: Vec<String> = d.mount_list.iter().map(|m| m.path.clone()).collect();
        for p in d.sentinel.mount_paths() {
            if !live.contains(&p) {
                d.forget(&p);
            }
        }
        Ok(d)
    }

    fn persist(&self) -> bool {
        !self.once && !self.cfg.dry_run
    }

    /// Tell systemd the loop is alive, between slow steps too, at most
    /// every few seconds. A step that hangs stops the pets and the watchdog
    /// restarts the service, as it should.
    fn pet(&mut self) {
        if self.last_pet.elapsed() >= Duration::from_secs(5) {
            crate::util::systemd_notify("WATCHDOG=1");
            self.last_pet = std::time::Instant::now();
        }
    }

    /// Forget all per-mount state of a mount that is gone.
    fn forget(&mut self, path: &str) {
        self.sentinel.forget_mount(path);
        self.sampler.forget(path);
        self.next_check.remove(path);
        self.rate_prev.remove(path);
        self.rates.remove(path);
        self.last_auto.remove(path);
        self.hot_mounts.remove(path);
        if let Some(s) = self.sched.as_mut() {
            s.forget(path);
        }
    }

    /// Live reload (spec CFG-2, CFG-3): an edited config applies within one
    /// tick; a broken one is logged with its line and the last good one stays.
    fn reload_if_changed(&mut self) {
        use crate::attrib::WalkScheduler;
        if self.once || self.watch.is_empty() {
            return;
        }
        let st = crate::config::stamp(&self.watch);
        if st == self.stamp {
            return;
        }
        self.stamp = st;
        match NotifyConfig::load_checked(&self.base_cfg.loaded.path) {
            Ok((mut c, s)) => {
                c.dry_run = self.base_cfg.dry_run;
                let old = &self.sentinel.settings;
                let walk_changed = s.walk != old.walk
                    || s.walk_every != old.walk_every
                    || s.walk_min_gap != old.walk_min_gap
                    || s.walk_trigger_bytes != old.walk_trigger_bytes
                    || s.walk_threads != old.walk_threads
                    || s.snapshot_dir != old.snapshot_dir;
                self.sentinel.settings = s;
                self.cfg = c;
                self.next_check.clear();
                self.last_mount_refresh = i64::MIN / 2;
                if walk_changed {
                    let st = &self.sentinel.settings;
                    self.sched = (st.walk && !self.cfg.dry_run).then(|| {
                        let mut w = WalkScheduler::new(
                            st.walk_every.as_secs() as i64,
                            st.walk_min_gap.as_secs() as i64,
                            st.walk_trigger_bytes,
                            st.walk_threads,
                            Some(st.snapshot_dir.clone()),
                        );
                        w.load_snapshots_async(&walk_mounts(&self.mount_list));
                        w
                    });
                    // The rescanner writes into the snapshot dir too;
                    // recreate it so it follows a changed location.
                    self.rescanner = (self.sched.is_some() && self.hooks.host_probes)
                        .then(|| crate::rescan::Rescanner::new(st.snapshot_dir.clone()));
                }
                tracing::info!(channels = ?self.cfg.channels(), "configuration reloaded");
            }
            Err(e) => {
                tracing::error!("configuration not applied, keeping the last good one: {e:#}");
            }
        }
    }

    /// The mounts now; per-mount state of mounts that left is dropped.
    fn refresh_mounts(&mut self, mono: i64) {
        if mono - self.last_mount_refresh < 60 {
            return;
        }
        self.last_mount_refresh = mono;
        let Ok(ms) = (self.hooks.mounts)(&self.sentinel.settings) else {
            return;
        };
        let gone: Vec<String> = self
            .mount_list
            .iter()
            .map(|m| m.path.clone())
            .chain(self.sentinel.mount_paths())
            .filter(|p| !ms.iter().any(|m| &m.path == p))
            .collect();
        for p in gone {
            self.forget(&p);
        }
        self.mount_list = ms;
    }

    /// One round of the main loop.
    pub fn tick(&mut self, mono: i64, wall: i64) {
        self.reload_if_changed();
        self.refresh_mounts(mono);
        let now = mono;
        let host = self.host.clone();
        let mut alerts = Vec::new();
        // Results of slow work finished since the last round.
        while let Some(findings) = self.smart.try_recv() {
            for f in findings {
                alerts.extend(self.sentinel.feed(f, false, now));
            }
        }
        while let Some(findings) = self.storage.try_recv() {
            let gone = storage_gone(
                &self.sentinel.held_keys(STORAGE_KEYS),
                &findings,
                &mut self.storage_missing,
            );
            for f in findings.into_iter().chain(gone) {
                alerts.extend(self.sentinel.feed(f, false, now));
            }
        }
        let mut ready: Vec<Alert> = Vec::new();
        while let Some(a) = self.slow.try_recv() {
            ready.extend(a);
        }
        let mut used: Vec<(String, u64)> = Vec::new();
        let mut pcts: Vec<(String, f64)> = Vec::new();
        let mut seen_remote: Vec<(u64, u64, u64, u64)> = Vec::new();
        // Write failures and filesystem errors from the journal (spec RT-4).
        if let Some(rx) = &self.journal_rx {
            while let Ok(e) = rx.try_recv() {
                alerts.extend(self.limiter.alert(&e, &host, now));
            }
        }
        let mut any_fast = false;
        let mount_list = self.mount_list.clone();
        for m in &mount_list {
            // Adaptive checks (spec MON-1): every `interval` while a disk is
            // healthy, every `fast_interval` once it is past a warning level.
            // Between them, local disks are sampled every 2 s (RT-1) and a
            // disk filling fast is judged at once (RT-2).
            let due = !self.next_check.get(&m.path).is_some_and(|t| now < *t);
            if !due && is_remote(&m.fstype) {
                continue;
            }
            let r = (self.hooks.statvfs)(&m.path);
            // A hung network mount takes up to 3 s to give up on.
            self.pet();
            let warn_pct = self.sentinel.settings.warn_pct;
            if !due {
                match &r {
                    Ok(u) => {
                        self.sampler.sample(&m.path, u, now, warn_pct);
                        if !self.sampler.fast(&m.path) {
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
                    if crate::attrib::walkable(&m.fstype) {
                        used.push((m.path.clone(), u.used));
                    }
                    pcts.push((m.path.clone(), u.used_pct()));
                    match self.rate_prev.get(&m.path).copied() {
                        Some((t0, u0)) if now - t0 >= 60 => {
                            self.rates.insert(
                                m.path.clone(),
                                (u.used as f64 - u0 as f64) / (now - t0) as f64,
                            );
                            self.rate_prev.insert(m.path.clone(), (now, u.used));
                        }
                        None => {
                            self.rate_prev.insert(m.path.clone(), (now, u.used));
                        }
                        _ => {}
                    }
                    if !is_remote(&m.fstype) {
                        self.sampler.sample(&m.path, &u, now, warn_pct);
                        any_fast |= self.sampler.fast(&m.path);
                        if let Some(p) = self.sampler.take(&m.path) {
                            let active = self.sentinel.level_of(&format!("space:{}", m.path));
                            let w = self.writers.recent_summary(3, now);
                            if let Some(a) = self.sampler.spike_alert(
                                &m.path,
                                &p,
                                &u,
                                active,
                                &self.sentinel.settings,
                                &host,
                                &w,
                                now,
                            ) {
                                alerts.push(a);
                            }
                        }
                    }
                    for a in self.sentinel.observe(m, &u, now) {
                        if needs_contents(m, &a) {
                            self.add_contents(m, u.used, a, &mut ready);
                        } else if needs_remote_top(m, &a, &self.sentinel.settings) {
                            self.add_remote_top(m, a, &mut ready);
                        } else {
                            alerts.push(a);
                        }
                    }
                    let st = &self.sentinel.settings;
                    let hot = u.used_pct() >= st.warn_pct
                        || u.inode_pct().is_some_and(|p| p >= st.inode_warn_pct);
                    self.hot_mounts.insert(m.path.clone(), hot);
                    let every = if hot { st.fast_interval } else { st.interval };
                    self.next_check
                        .insert(m.path.clone(), now + every.as_secs().max(1) as i64);
                    alerts.extend(self.sentinel.feed(responding(&m.path, None), false, now));
                }
                Err(e) => {
                    // Reschedule even on failure; otherwise a mount whose
                    // statvfs errors is retried every loop forever.
                    self.next_check.insert(
                        m.path.clone(),
                        now + self.sentinel.settings.interval.as_secs().max(1) as i64,
                    );
                    let msg = format!("{e:#}");
                    if msg.contains("not responding") {
                        alerts.extend(self.sentinel.feed(
                            responding(&m.path, Some(&msg)),
                            false,
                            now,
                        ));
                    } else {
                        tracing::debug!("skipping {}: {msg}", m.path);
                    }
                }
            }
        }
        // Rescan where it grows (spec RT-7, INT-4): disks filling fast or
        // growing 1 MiB/s or more over the last 20+ s. The look at what is
        // being written and the walk run on the rescan thread.
        if let Some(r) = self.rescanner.as_mut() {
            let growing: Vec<String> = mount_list
                .iter()
                .filter(|m| !is_remote(&m.fstype) && crate::attrib::walkable(&m.fstype))
                .filter(|m| {
                    self.sampler.fast(&m.path)
                        || self
                            .sampler
                            .rate(&m.path)
                            .is_some_and(|r| r >= (1 << 20) as f64)
                })
                .map(|m| m.path.clone())
                .collect();
            r.tick(&growing, now);
            alerts.extend(r.collect(&host, now, wall));
        }
        if self.hooks.host_probes {
            // Writers per unit: every minute, every 2 s while a disk is past
            // its warning level or filling fast (spec RT-5).
            let hot_any = any_fast || self.hot_mounts.values().any(|h| *h);
            if now - self.last_writers >= if hot_any { 2 } else { 60 } {
                self.writers.sample(now);
                self.last_writers = now;
            }
            if now - self.last_probe >= 60 {
                self.last_probe = now;
                alerts.extend(self.probe(now));
            }
        }
        self.pet();
        alerts.extend(self.auto(&pcts, now, &host));
        if now - self.last_regrow >= 60 {
            self.last_regrow = now;
            let dir = self.sentinel.settings.snapshot_dir.clone();
            let h = host.clone();
            let job = move || crate::auto::regrowth(&dir, &h, wall);
            if self.once {
                alerts.extend(job());
            } else if !self.slow.submit(job) {
                // Busy: try again next round.
                self.last_regrow = now - 60;
            }
        }
        self.walks(&alerts, &used, now, &host);
        alerts.extend(ready);
        let decisions = self.sentinel.admit(alerts, now);
        let sent_any = !decisions.is_empty();
        for d in decisions {
            (self.hooks.deliver)(&self.cfg, d, wall);
        }
        // Saved right after an alert went out (a crash then must not send
        // it again), otherwise with the status report.
        if self.persist()
            && self.sentinel.dirty
            && (sent_any || now - self.last_status >= STATUS_EVERY)
        {
            self.save_state(mono, wall);
        }
        if self.persist() && now - self.last_status >= STATUS_EVERY {
            self.last_status = now;
            self.write_status(mono, wall);
        }
        crate::util::systemd_notify("WATCHDOG=1");
        self.last_pet = std::time::Instant::now();
    }

    /// Say what fills a tmpfs (spec MON-11): a walk of it and a /proc scan
    /// for deleted files held open, on the slow worker. The alert goes out
    /// when that is done (next round), or as it is if the worker is busy.
    fn add_contents(&mut self, m: &Mount, used: u64, mut a: Alert, ready: &mut Vec<Alert>) {
        let path = m.path.clone();
        if self.once {
            a.body.push_str(&tmpfs_contents(&path, used, 5));
            ready.push(a);
            return;
        }
        let mut job_alert = a.clone();
        let submitted = self.slow.submit(move || {
            // The alert goes out even if listing the contents fails.
            let extra = std::panic::catch_unwind(|| tmpfs_contents(&path, used, 5));
            job_alert.body.push_str(&extra.unwrap_or_default());
            vec![job_alert]
        });
        if !submitted {
            ready.push(a);
        }
    }

    /// Name the biggest folders of a full network share: a short,
    /// time-boxed look at its top levels on the slow worker (never a walk
    /// of the whole share; a server that does not answer is left alone).
    fn add_remote_top(&mut self, m: &Mount, mut a: Alert, ready: &mut Vec<Alert>) {
        let path = m.path.clone();
        let budget = Duration::from_secs(10);
        if self.once {
            a.body.push_str(&crate::storage::remote_top(&path, budget));
            ready.push(a);
            return;
        }
        let mut job_alert = a.clone();
        let submitted = self.slow.submit(move || {
            let extra = std::panic::catch_unwind(|| crate::storage::remote_top(&path, budget));
            job_alert.body.push_str(&extra.unwrap_or_default());
            vec![job_alert]
        });
        if !submitted {
            ready.push(a);
        }
    }

    /// Storage probes (ZFS pools, btrfs device errors, hardware RAID, LVM
    /// thin pools, quotas) on their own worker, every `[storage] every`.
    fn storage_probe(&mut self, now: i64) -> Vec<crate::probes::Finding> {
        let st = &self.sentinel.settings;
        let cfg = st.storage.clone();
        if !cfg.probes || now - self.last_storage < cfg.every.as_secs() as i64 {
            return Vec::new();
        }
        let (warn, crit) = (st.warn_pct, st.crit_pct);
        let quota = cfg.quota_alerts.then_some(cfg.quota_pct);
        let job = move || {
            let want = crate::storage::Want {
                health: true,
                quotas: quota.is_some(),
                snapshots: false,
                reserved: false,
            };
            crate::storage::findings(&crate::storage::collect(want), warn, crit, quota)
        };
        if self.once {
            self.last_storage = now;
            return job();
        }
        if self.storage.pending() == 0 && self.storage.submit(job) {
            self.last_storage = now;
        }
        Vec::new()
    }

    /// Health probes, once a minute: quick reads of /sys and /proc inline,
    /// SMART (up to 20 s a disk) on its own worker, hourly.
    fn probe(&mut self, now: i64) -> Vec<Alert> {
        let mut out = Vec::new();
        let mut findings = crate::probes::ext4_errors("/sys");
        if let Ok(t) = std::fs::read_to_string("/proc/mdstat") {
            findings.extend(crate::probes::mdstat(&t));
        }
        let mut doubling = Vec::new();
        if let Ok(t) = std::fs::read_to_string("/proc/diskstats") {
            doubling.extend(self.latency.sample(&t, 50.0, 250.0));
        }
        if let Ok(t) = std::fs::read_to_string("/proc/pressure/io") {
            doubling.extend(crate::probes::psi("io", &t, 30.0, 60.0));
        }
        if let Ok(t) = std::fs::read_to_string("/proc/pressure/memory") {
            doubling.extend(crate::probes::psi("memory", &t, 20.0, 50.0));
        }
        if now - self.last_smart >= 3600 && !self.disks.is_empty() {
            let disks = self.disks.clone();
            if self.once {
                findings.extend(crate::probes::smart(&disks));
                self.last_smart = now;
            } else if self.smart.pending() == 0
                && self.smart.submit(move || crate::probes::smart(&disks))
            {
                self.last_smart = now;
            }
        }
        findings.extend(self.storage_probe(now));
        for f in findings {
            out.extend(self.sentinel.feed(f, false, now));
        }
        for f in doubling {
            out.extend(self.sentinel.feed(f, true, now));
        }
        out
    }

    /// Automatic cleanup (spec 4.5): only when the user enabled and
    /// approved it, per disk at its start level, never in a dry run.
    fn auto(&mut self, pcts: &[(String, f64)], now: i64, host: &str) -> Vec<Alert> {
        let mut out = Vec::new();
        // Quarantined items past their days are purged hourly (dux undo).
        crate::quarantine::sentinel_tick(self.once, self.cfg.dry_run);
        let auto = self.sentinel.settings.auto.clone();
        // Once per policy: approved folders the sandboxed service cannot change.
        if auto.enabled && self.auto_checked.as_ref() != Some(&auto) {
            self.auto_checked = Some(auto.clone());
            let ro = crate::auto::unwritable(&auto);
            if !ro.is_empty() {
                out.push(Alert {
                    severity: Severity::Warning,
                    title: "automatic cleanup cannot change its approved folders".into(),
                    body: format!(
                        "read-only for dux-sentinel: {}. Run `dux auto allow` (or dux setup) to let the service change them.",
                        ro.join(", ")
                    ),
                    key: "auto:readonly".into(),
                    host: host.to_string(),
                });
            }
        }
        if !auto.enabled || self.cfg.dry_run {
            return out;
        }
        for (mp, pct) in pcts {
            let due = now - self.last_auto.get(mp).copied().unwrap_or(0) >= 600;
            if *pct < auto.start_pct
                || !due
                || self
                    .auto_busy
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                continue;
            }
            self.last_auto.insert(mp.clone(), now);
            let (cfg2, pol, host2, mp2) =
                (self.cfg.clone(), auto.clone(), host.to_string(), mp.clone());
            let dir = self.sentinel.settings.snapshot_dir.clone();
            let busy = self.auto_busy.clone();
            let job = move || {
                // Always clear `auto_busy`, even if the run panics, so
                // automatic cleanup is not disabled until restart.
                struct Reset(std::sync::Arc<std::sync::atomic::AtomicBool>);
                impl Drop for Reset {
                    fn drop(&mut self) {
                        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                let _reset = Reset(busy);
                if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::auto::run_live(&cfg2, &pol, &host2, &mp2, &dir);
                })) {
                    tracing::error!(
                        "automatic cleanup panicked: {}",
                        crate::util::panic_text(&*p)
                    );
                }
            };
            if self.once {
                job();
            } else if crate::util::spawn_named("dux-auto", job).is_err() {
                tracing::warn!("cannot start automatic cleanup: no thread");
                self.auto_busy
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        out
    }

    /// Background walks: early on disk alerts, and the attribution alert
    /// for a finished walk (it may scan /proc for deleted files: slow
    /// worker).
    fn walks(&mut self, alerts: &[Alert], used: &[(String, u64)], now: i64, host: &str) {
        let Some(s) = self.sched.as_mut() else {
            return;
        };
        for a in alerts {
            // Only disk alerts name a mount to walk (not enospc:<unit>...).
            if let Some((kind, mount)) = a.key.split_once(':') {
                if matches!(kind, "space" | "inodes" | "fill" | "burst" | "spike") {
                    s.note_alert(mount, a.severity);
                }
            }
        }
        s.poll(now, used);
        let Some((mount, reason, tree, changes)) = s.collect(now) else {
            return;
        };
        let used_now = used.iter().find(|(m, _)| *m == mount).map(|(_, u)| *u);
        let w = self.writers.summary(3);
        let w = if w.is_empty() {
            self.writers.recent_summary(3, now)
        } else {
            w
        };
        let host = host.to_string();
        let job = move || {
            let a = crate::attrib::attribution_alert(
                &host, &mount, reason, &tree, &changes, used_now, &w,
            );
            drop(tree);
            crate::attrib::WalkScheduler::release_memory();
            a.into_iter().collect()
        };
        if !self.slow.submit(job) {
            tracing::warn!("background worker busy; a walk's attribution alert is skipped");
        }
    }

    fn save_state(&mut self, mono: i64, wall: i64) {
        let dir = self.sentinel.settings.snapshot_dir.clone();
        match self.sentinel.save_state(&dir, mono, wall) {
            Ok(()) => self.state_failing = false,
            Err(e) => {
                if !self.state_failing {
                    tracing::error!(
                        "alert state not saved (active alerts may repeat after a restart): {e:#}"
                    );
                }
                self.state_failing = true;
            }
        }
    }

    fn status_json(&self, mono: i64, wall: i64) -> serde_json::Value {
        let st = &self.sentinel.settings;
        let alerts: Vec<serde_json::Value> = self
            .sentinel
            .active()
            .into_iter()
            .map(|(k, s)| serde_json::json!({"key": k, "severity": s}))
            .collect();
        serde_json::json!({
            "t": wall, "mono": mono, "boot_id": self.boot_id,
            "stale_after": STATUS_STALE_SECS,
            "started": self.started, "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION"),
            "host": self.host, "check_every": st.interval.as_secs(),
            "check_every_when_warning": st.fast_interval.as_secs(),
            "alerts": alerts, "growth_bytes_per_second": self.rates,
            "automatic_cleanup": st.auto.enabled,
        })
    }

    fn write_status(&mut self, mono: i64, wall: i64) {
        let v = self.status_json(mono, wall);
        match write_status(&self.sentinel.settings.snapshot_dir, &v) {
            Ok(()) => {
                if self.status_failing {
                    tracing::info!("status report written again");
                }
                self.status_failing = false;
            }
            Err(e) => {
                // Once, not every 5 s; health checks see the report go stale.
                if !self.status_failing {
                    tracing::error!(
                        "status report not written (health and /metrics go stale): {e:#}"
                    );
                }
                self.status_failing = true;
            }
        }
    }

    /// The next sleep: every 2 s (RT-1); each disk is judged only when due.
    pub fn period(&self) -> Duration {
        let st = &self.sentinel.settings;
        st.fast_interval.min(st.interval).min(SAMPLE_EVERY)
    }
}

/// A tmpfs space alert (not a recovery) says what fills it.
fn needs_contents(m: &Mount, a: &Alert) -> bool {
    m.fstype == "tmpfs"
        && a.key == format!("space:{}", m.path)
        && matches!(a.severity, Severity::Warning | Severity::Critical)
}

/// A network share's space alert (not a recovery) names its biggest
/// top-level folders, unless `[storage] remote_top` is off.
fn needs_remote_top(m: &Mount, a: &Alert, st: &Settings) -> bool {
    st.storage.remote_top
        && is_remote(&m.fstype)
        && a.key == format!("space:{}", m.path)
        && matches!(a.severity, Severity::Warning | Severity::Critical)
}

fn walk_mounts(ms: &[Mount]) -> Vec<String> {
    ms.iter()
        .filter(|m| crate::attrib::walkable(&m.fstype))
        .map(|m| m.path.clone())
        .collect()
}

/// Main-loop rounds that may panic in a row before the daemon gives up
/// (and systemd restarts it).
const MAX_PANICS: u32 = 5;

/// Run until stopped. With `once`, take one sample, alert on thresholds
/// (growth needs history, so it is skipped) and exit.
pub fn run(cfg: &NotifyConfig, settings: Settings, once: bool) -> Result<()> {
    tracing::info!(
        channels = ?cfg.channels(),
        interval_s = settings.interval.as_secs(),
        warn_pct = settings.warn_pct,
        crit_pct = settings.crit_pct,
        walk = settings.walk,
        "dux sentinel started"
    );
    let mut d = Daemon::new(
        cfg,
        settings,
        once,
        Hooks::system(once),
        crate::util::mono_secs(),
        crate::util::now_secs(),
    )?;
    for h in hidden_by_sandbox() {
        tracing::warn!(
            "{h} is a mount only inside this service (sandbox); walks and snapshots cannot see what is there"
        );
    }
    crate::util::systemd_notify("READY=1\nSTATUS=watching free space and inodes");
    let mut panics = 0;
    loop {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            d.tick(crate::util::mono_secs(), crate::util::now_secs())
        }));
        match r {
            Ok(()) => panics = 0,
            Err(p) => {
                panics += 1;
                tracing::error!(
                    "the main loop panicked ({panics} in a row): {}",
                    crate::util::panic_text(&*p)
                );
                anyhow::ensure!(
                    panics < MAX_PANICS,
                    "the main loop panicked {panics} times in a row; stopping"
                );
            }
        }
        if once {
            return Ok(());
        }
        std::thread::sleep(d.period());
    }
}

/// Run cleanup up to `level`, safest first, stopping once the disk holding
/// /var/log is at or below `target_pct`; report what was done.
#[cfg(test)]
mod tests {
    #[test]
    fn concurrent_usage_checks_of_one_mount_both_answer() {
        let hs: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| statvfs("/").is_ok()))
            .collect();
        assert!(hs.into_iter().all(|h| h.join().unwrap()));
    }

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
        assert_eq!(paths, vec!["/", "/run", "/run/user/0", "/boot", "/mnt/nas"]);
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

    // ------------------------------------------------------------ daemon

    use std::cell::RefCell;
    use std::rc::Rc;

    const T0: i64 = crate::util::MONO_BASE + 10_000;
    const W0: i64 = 1_800_000_000;

    #[derive(Clone, Default)]
    struct Fake {
        mounts: Rc<RefCell<Vec<Mount>>>,
        usage: Rc<RefCell<HashMap<String, Usage>>>,
        checks: Rc<RefCell<Vec<String>>>,
        sent: Rc<RefCell<Vec<(Severity, String, i64)>>>,
    }

    impl Fake {
        fn hooks(&self) -> Hooks {
            let (m, u, c, s) = (
                self.mounts.clone(),
                self.usage.clone(),
                self.checks.clone(),
                self.sent.clone(),
            );
            Hooks {
                mounts: Box::new(move |_| Ok(m.borrow().clone())),
                statvfs: Box::new(move |p| {
                    c.borrow_mut().push(p.to_string());
                    u.borrow()
                        .get(p)
                        .copied()
                        .ok_or_else(|| anyhow::anyhow!("no such mount"))
                }),
                deliver: Box::new(move |_, d, wall| {
                    s.borrow_mut().push((d.alert.severity, d.alert.key, wall))
                }),
                host_probes: false,
            }
        }
        fn set(&self, path: &str, pct: u64) {
            if !self.mounts.borrow().iter().any(|m| m.path == path) {
                self.mounts.borrow_mut().push(mount(path));
            }
            self.usage.borrow_mut().insert(path.into(), at_pct(pct));
        }
        fn remove(&self, path: &str) {
            self.mounts.borrow_mut().retain(|m| m.path != path);
            self.usage.borrow_mut().remove(path);
        }
        fn keys(&self) -> Vec<String> {
            self.sent
                .borrow()
                .iter()
                .map(|(_, k, _)| k.clone())
                .collect()
        }
    }

    fn tmpdir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dux-daemon-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn quiet(dir: &std::path::Path) -> Settings {
        Settings {
            walk: false,
            snapshot_dir: dir.to_path_buf(),
            ..Settings::default()
        }
    }

    fn daemon(f: &Fake, dir: &std::path::Path, mono: i64, wall: i64) -> Daemon {
        Daemon::new(
            &NotifyConfig::default(),
            quiet(dir),
            false,
            f.hooks(),
            mono,
            wall,
        )
        .unwrap()
    }

    fn status(dir: &std::path::Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join(STATUS_FILE)).unwrap()).unwrap()
    }

    fn active_keys(dir: &std::path::Path) -> Vec<String> {
        status(dir)["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["key"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_wall_clock_step_back_does_not_stop_checks() {
        let dir = tmpdir("clock");
        let f = Fake::default();
        f.set("/data", 50);
        let mut d = daemon(&f, &dir, T0, W0);
        d.tick(T0, W0);
        assert!(f.sent.borrow().is_empty());
        // Free space shrinks (reserved blocks, not a fast writer, so it is
        // judged at the next regular check); then the wall clock is set
        // back a day (NTP, a manual date). Schedules run on the monotonic
        // clock: the next check is still due a minute later.
        f.usage.borrow_mut().insert(
            "/data".into(),
            Usage {
                avail: 5 * GIB,
                ..at_pct(50)
            },
        );
        let back = W0 - 86_400;
        for i in 1..=31 {
            d.tick(T0 + 2 * i, back + 2 * i);
        }
        let sent = f.sent.borrow().clone();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].1, "space:/data");
        assert_eq!(sent[0].2, back + 60, "people see the wall time");
        let s = status(&dir);
        assert_eq!(s["t"].as_i64(), Some(back + 60));
        assert_eq!(s["mono"].as_i64(), Some(T0 + 60));
        // A step forward does not make every timer fire either.
        let checks = f.checks.borrow().len();
        d.tick(T0 + 64, W0 + 30 * 86_400);
        assert_eq!(f.checks.borrow().len(), checks + 1, "one 2 s sample");
        assert_eq!(f.sent.borrow().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mount_that_leaves_takes_its_state_and_alerts_with_it() {
        let dir = tmpdir("prune");
        let f = Fake::default();
        f.set("/", 40);
        f.set("/data", 96);
        let mut d = daemon(&f, &dir, T0, W0);
        d.tick(T0, W0);
        assert!(f.keys().contains(&"space:/data".to_string()));
        assert!(active_keys(&dir).contains(&"space:/data".to_string()));
        for i in 1..=35 {
            d.tick(T0 + 2 * i, W0 + 2 * i);
        }
        assert!(d.rates.contains_key("/data") && d.sampler.knows("/data"));
        f.remove("/data");
        d.tick(T0 + 130, W0 + 130);
        assert_eq!(active_keys(&dir), Vec::<String>::new());
        assert!(!d.sentinel.knows_mount("/data"));
        assert!(!d.sampler.knows("/data"));
        assert!(!d.next_check.contains_key("/data"));
        assert!(!d.rates.contains_key("/data") && !d.rate_prev.contains_key("/data"));
        assert!(!d.hot_mounts.contains_key("/data"));
        assert!(d.sentinel.knows_mount("/"), "the others stay");
        // No recovery alert for a mount that is simply gone.
        assert_eq!(f.sent.borrow().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_does_not_send_active_alerts_again() {
        let dir = tmpdir("persist");
        let f = Fake::default();
        f.set("/data", 96);
        let mut d = daemon(&f, &dir, T0, W0);
        d.tick(T0, W0);
        assert_eq!(f.keys(), vec!["space:/data"]);
        assert!(dir.join(ALERT_STATE_FILE).exists());
        drop(d);
        // Restarted (a new boot even: the monotonic clock is different).
        let mut d = daemon(&f, &dir, crate::util::MONO_BASE + 50, W0 + 30);
        d.tick(crate::util::MONO_BASE + 50, W0 + 30);
        assert_eq!(f.keys().len(), 1, "not sent again: {:?}", f.keys());
        assert_eq!(active_keys(&dir), vec!["space:/data"]);
        // Clearing still works across the restart (after the 2 min hold).
        f.set("/data", 50);
        for i in 1..=80 {
            d.tick(crate::util::MONO_BASE + 50 + 2 * i, W0 + 30 + 2 * i);
        }
        let sent = f.sent.borrow().clone();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[1].0, Severity::Recovered);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_or_foreign_alert_state_is_ignored() {
        let dir = tmpdir("corrupt");
        let f = Fake::default();
        f.set("/data", 96);
        for junk in ["{not json", "[]", r#"{"version":9,"conds":{}}"#] {
            std::fs::write(dir.join(ALERT_STATE_FILE), junk).unwrap();
            f.sent.borrow_mut().clear();
            let mut d = daemon(&f, &dir, T0, W0);
            d.tick(T0, W0);
            assert_eq!(f.keys(), vec!["space:/data"], "fresh start for {junk}");
        }
        // A saved condition of a mount that is gone is dropped at start.
        let mut s = Sentinel::new(quiet(&dir), "h".into());
        s.observe(&mount("/old"), &at_pct(97), T0);
        s.save_state(&dir, T0, W0).unwrap();
        let d = daemon(&f, &dir, T0, W0);
        assert!(!d.sentinel.knows_mount("/old"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_times_survive_a_reboot_and_a_clock_set_back() {
        let dir = tmpdir("times");
        let mut s = Sentinel::new(quiet(&dir), "h".into());
        let a = s.observe(&mount("/"), &at_pct(90), T0);
        s.admit(a, T0);
        s.save_state(&dir, T0 + 100, W0 + 100).unwrap();
        // New boot, monotonic clock near its start; wall moved on 50 s.
        let mut r = Sentinel::new(quiet(&dir), "h".into());
        let m = crate::util::MONO_BASE + 5;
        assert_eq!(r.load_state(&dir, m, W0 + 150), 1);
        assert_eq!(r.conds["space:/"].last_sent, m - 150);
        assert_eq!(r.sent.len(), 1);
        // Wall clock set back below the saved time: counts as just now.
        let mut r = Sentinel::new(quiet(&dir), "h".into());
        r.load_state(&dir, m, W0 - 1000);
        assert_eq!(r.conds["space:/"].last_sent, m);
        assert_eq!(r.level_of("space:/"), Level::Warning);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_edits_apply_live_and_broken_ones_are_ignored() {
        let dir = tmpdir("reload");
        let toml = dir.join("dux.toml");
        let write = |warn: &str, walk: bool| {
            std::fs::write(
                &toml,
                format!(
                    "[disk]\nwarn_pct = {warn}\n[attribution]\nenabled = {walk}\nsnapshot_dir = \"{}\"\n",
                    dir.display()
                ),
            )
            .unwrap();
        };
        write("80", false);
        let (cfg, st) = NotifyConfig::load_checked(&toml).unwrap();
        let f = Fake::default();
        // Not a real folder: the walk this test switches on finds nothing.
        f.set("/nonexistent-dux-test", 82);
        let mut d = Daemon::new(&cfg, st, false, f.hooks(), T0, W0).unwrap();
        d.tick(T0, W0);
        assert_eq!(f.keys(), vec!["space:/nonexistent-dux-test"]);
        // Raised to 90: the warning clears after the hold.
        write("90.0", false);
        d.tick(T0 + 2, W0 + 2);
        assert_eq!(d.sentinel.settings.warn_pct, 90.0);
        assert!(d.sched.is_none());
        // Broken: logged, the last good one stays.
        std::fs::write(&toml, "[disk]\nwarn_pct = \"lots\"\n").unwrap();
        d.tick(T0 + 4, W0 + 4);
        assert_eq!(d.sentinel.settings.warn_pct, 90.0);
        std::fs::write(&toml, "[disk]\nwarn_pct = 97\ncrit_pct = 95\n").unwrap();
        d.tick(T0 + 6, W0 + 6);
        assert_eq!(
            d.sentinel.settings.warn_pct, 90.0,
            "warn above crit refused"
        );
        // Walks switched on: the scheduler follows.
        write("90", true);
        d.tick(T0 + 8, W0 + 8);
        assert!(d.sched.is_some());
        for i in 5..=70 {
            d.tick(T0 + 2 * i, W0 + 2 * i);
        }
        let sent = f.sent.borrow().clone();
        assert_eq!(sent.last().unwrap().0, Severity::Recovered, "{sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tmpfs_alert_lists_its_contents_from_the_worker() {
        let dir = tmpdir("tmpfs-worker");
        let shm = dir.join("shm");
        std::fs::create_dir_all(&shm).unwrap();
        std::fs::write(shm.join("blob"), vec![1u8; 2 << 20]).unwrap();
        let path = shm.to_string_lossy().into_owned();
        let f = Fake::default();
        f.mounts.borrow_mut().push(Mount {
            path: path.clone(),
            fstype: "tmpfs".into(),
            device: "tmpfs".into(),
            dev_id: "0:9".into(),
        });
        f.usage.borrow_mut().insert(path.clone(), at_pct(96));
        let mut d = daemon(&f, &dir, T0, W0);
        d.tick(T0, W0);
        // The walk runs on the worker; the alert goes out when it is done.
        let mut t = T0;
        while f.sent.borrow().is_empty() && t < T0 + 200 {
            std::thread::sleep(Duration::from_millis(20));
            t += 2;
            d.tick(t, W0 + t - T0);
        }
        assert_eq!(f.keys(), vec![format!("space:{path}")]);
        assert_eq!(d.slow.pending(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_write_errors_are_reported_and_age_uses_the_monotonic_clock() {
        let dir = tmpdir("status");
        // The snapshot dir is a file: every write fails, the loop goes on.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, "x").unwrap();
        let f = Fake::default();
        f.set("/", 10);
        let mut d = daemon(&f, &blocker, T0, W0);
        d.tick(T0, W0);
        assert!(d.status_failing);
        d.sentinel.settings.snapshot_dir = dir.clone();
        d.tick(T0 + 6, W0 + 6);
        assert!(!d.status_failing);
        let s = status(&dir);
        assert_eq!(s["stale_after"].as_i64(), Some(STATUS_STALE_SECS));
        // Written in this boot: age from the monotonic clock, whatever
        // the wall clock says.
        let mut v = s.clone();
        v["mono"] = serde_json::json!(crate::util::mono_secs() - 7);
        let age = status_age(&v, 0);
        assert!((7..=9).contains(&age), "{age}");
        v["boot_id"] = serde_json::json!("another-boot");
        assert_eq!(status_age(&v, W0 + 6 + 40), 40);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn criticals_have_their_own_hourly_cap() {
        let mut s = Sentinel::new(Settings::default(), "h".into());
        let crit = |i: usize| Alert {
            severity: Severity::Critical,
            title: "t".into(),
            body: String::new(),
            key: format!("x:{i}"),
            host: "h".into(),
        };
        let d = s.admit((0..150).map(crit).collect(), 0);
        assert_eq!(d.len(), CRITICAL_MAX_PER_HOUR);
        let d = s.admit(vec![crit(999)], 3600);
        assert_eq!(d.len(), 1);
        assert!(d[0]
            .alert
            .body
            .contains("50 critical alerts were held back"));
    }

    #[test]
    fn hung_usage_checks_are_capped() {
        // Fill the in-flight table as if checks hung.
        let fake: Vec<String> = (0..MAX_HUNG_STATVFS)
            .map(|i| format!("/hung-test-{i}"))
            .collect();
        {
            let mut f = STATVFS_IN_FLIGHT.lock().unwrap();
            for p in &fake {
                f.push((p.clone(), std::time::Instant::now()));
            }
        }
        let e = statvfs_within("/", Duration::from_secs(3)).unwrap_err();
        STATVFS_IN_FLIGHT
            .lock()
            .unwrap()
            .retain(|(p, _)| !fake.contains(p));
        assert!(format!("{e:#}").contains("not responding"), "{e:#}");
        assert!(statvfs("/").is_ok());
    }

    #[test]
    fn deleted_holders_are_found_in_a_given_proc() {
        let root = tmpdir("fakeproc");
        let proc_root = root.join("proc");
        let mk = |pid: &str, comm: &str, links: &[&str], maps: &str| {
            let p = proc_root.join(pid);
            std::fs::create_dir_all(p.join("fd")).unwrap();
            std::fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(p.join("maps"), maps).unwrap();
            for (i, l) in links.iter().enumerate() {
                std::os::unix::fs::symlink(l, p.join("fd").join(i.to_string())).unwrap();
            }
        };
        mk(
            "10",
            "postgres",
            &["/dev/shm/a (deleted)", "/dev/shm/b (deleted)"],
            "",
        );
        mk(
            "11",
            "chrome",
            &["/dev/shm/c"],
            "7f00-7f10 rw-s 0 00:1 9 /dev/shm/.org.chromium.x (deleted)\n",
        );
        mk("12", "other", &["/tmp/x (deleted)"], "");
        std::fs::create_dir_all(proc_root.join("self")).unwrap();
        let who = deleted_holders_in(&proc_root, "/dev/shm", 3);
        assert_eq!(who, vec!["postgres (pid 10)", "chrome (pid 11)"]);
        assert_eq!(deleted_holders_in(&proc_root, "/dev/shm/", 1).len(), 1);
        assert!(deleted_holders_in(&root.join("none"), "/dev/shm", 3).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn numeric_settings_are_range_checked() {
        for (k, v) in [
            ("DUX_MAX_ALERTS_PER_HOUR", "-1"),
            ("DUX_MAX_ALERTS_PER_HOUR", "NaN"),
            ("DUX_WORSEN_PCT", "-5"),
            ("DUX_WORSEN_PCT", "inf"),
            ("DUX_FILL_WARN_HOURS", "0"),
            ("DUX_WALL_MAX_PER_HOUR", "1e9"),
            ("DUX_WALK_THREADS", "0"),
            ("DUX_NOTIFY_TIMEOUT", "0"),
            ("DUX_NOTIFY_TIMEOUT", "600"),
            ("DUX_BURST_WINDOW", "30s"),
            ("DUX_EASE_AFTER", "1000d"),
            ("DUX_WARN_PCT", "NaN"),
        ] {
            let mut c = NotifyConfig::default();
            c.raw.insert(k.into(), v.into());
            let e = Settings::from_config(&c).unwrap_err();
            assert!(format!("{e:#}").contains(k), "{k}={v}: {e:#}");
        }
        let mut c = NotifyConfig::default();
        c.raw.insert("DUX_NOTIFY_TIMEOUT".into(), "120".into());
        c.raw.insert("DUX_WALK_THREADS".into(), "16".into());
        assert_eq!(Settings::from_config(&c).unwrap().walk_threads, 16);
    }

    #[test]
    fn the_main_loop_period_and_the_once_mode() {
        let dir = tmpdir("once");
        let f = Fake::default();
        f.set("/data", 96);
        let mut d = Daemon::new(
            &NotifyConfig::default(),
            quiet(&dir),
            true,
            f.hooks(),
            T0,
            W0,
        )
        .unwrap();
        assert_eq!(d.period(), SAMPLE_EVERY);
        d.tick(T0, W0);
        assert_eq!(f.keys(), vec!["space:/data"]);
        assert!(
            !dir.join(ALERT_STATE_FILE).exists() && !dir.join(STATUS_FILE).exists(),
            "--once leaves the daemon's state alone"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_alerts_clear_after_two_reports_without_them() {
        let f = |k: &str, l: Level| crate::probes::Finding {
            key: k.into(),
            level: l,
            value: 0.0,
            title: String::new(),
            body: String::new(),
        };
        let held = vec!["thinpool:vg/pool".to_string(), "zpool:tank".to_string()];
        let mut miss = HashMap::new();
        // tank is still reported; the pool is missing once: nothing yet.
        let r = storage_gone(&held, &[f("zpool:tank", Level::Warning)], &mut miss);
        assert!(r.is_empty());
        // Seen again in between: the count starts over.
        let r = storage_gone(&held, &[f("thinpool:vg/pool", Level::Warning)], &mut miss);
        assert!(r.is_empty());
        assert!(miss.contains_key("zpool:tank"));
        let r = storage_gone(&held, &[], &mut miss);
        assert_eq!(r.len(), 1, "tank: second report in a row without it");
        assert_eq!((r[0].key.as_str(), r[0].level), ("zpool:tank", Level::Ok));
        let r = storage_gone(&held, &[], &mut miss);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].key, "thinpool:vg/pool");
        // A key no longer held is forgotten.
        let r = storage_gone(&[], &[], &mut miss);
        assert!(r.is_empty() && miss.is_empty());
    }
}
