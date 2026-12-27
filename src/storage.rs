//! Storage the plain usage checks cannot see (spec MON-8, MON-11): memory
//! filesystems, ZFS pools, btrfs device errors, hardware RAID, quotas,
//! snapshots, LVM thin pools, reserved blocks, and a short look at a full
//! network share.
//!
//! Every outside tool runs only where it is installed, from an argument
//! vector (never a shell), with a time and output cap; a missing tool, or
//! one that fails, is skipped quietly. Nothing here changes storage
//! settings or deletes anything: advice is text only. The sentinel runs
//! `collect` on a worker every few minutes, never on its main loop.

use crate::probes::Finding;
use crate::sentinel::Level;
use crate::util::{human, CommandExt};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// `[storage]` settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// ZFS pools, btrfs device errors, hardware RAID, LVM thin pools, quotas.
    pub probes: bool,
    /// How often those are checked.
    pub every: Duration,
    /// Alert when a user, group or project nears its hard quota.
    pub quota_alerts: bool,
    /// ...at this share of the hard limit.
    pub quota_pct: f64,
    /// When a network share fills, name its biggest top-level folders.
    pub remote_top: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            probes: true,
            every: Duration::from_secs(300),
            quota_alerts: true,
            quota_pct: 90.0,
            remote_top: true,
        }
    }
}

impl Config {
    pub fn from_raw(get: &dyn Fn(&str) -> Option<String>) -> Result<Config> {
        let mut c = Config::default();
        let flag = |k: &str, d: bool| -> bool {
            get(k).map_or(d, |v| {
                matches!(v.to_ascii_lowercase().as_str(), "1" | "yes" | "true" | "on")
            })
        };
        c.probes = flag("DUX_STORAGE_PROBES", c.probes);
        c.quota_alerts = flag("DUX_QUOTA_ALERTS", c.quota_alerts);
        c.remote_top = flag("DUX_REMOTE_TOP", c.remote_top);
        if let Some(v) = get("DUX_STORAGE_EVERY") {
            let n = crate::util::parse_duration(&v)
                .with_context(|| format!("DUX_STORAGE_EVERY={v}"))?;
            anyhow::ensure!(
                (60..=crate::config::MAX_DURATION_SECS).contains(&n),
                "DUX_STORAGE_EVERY must be between 1m and a year"
            );
            c.every = Duration::from_secs(n as u64);
        }
        if let Some(v) = get("DUX_QUOTA_PCT") {
            let x: f64 = v
                .trim_end_matches('%')
                .parse()
                .with_context(|| format!("DUX_QUOTA_PCT={v}"))?;
            anyhow::ensure!((1.0..=100.0).contains(&x), "DUX_QUOTA_PCT must be 1-100");
            c.quota_pct = x;
        }
        Ok(c)
    }
}

// ---------------------------------------------------------------------------
// Mounts
// ---------------------------------------------------------------------------

/// One line of mountinfo, with the options the usage checks do not need.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct MountRow {
    pub path: String,
    pub fstype: String,
    pub device: String,
    /// Per-mount options (`rw`, `ro`, ...).
    pub mount_opts: String,
    /// Filesystem options (`usrquota`, `prjquota`, ...).
    pub super_opts: String,
    pub dev_id: String,
}

/// Every mount in mountinfo, in order, unescaped.
pub fn mount_rows(text: &str) -> Vec<MountRow> {
    let un = crate::sentinel::unescape_mount;
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let lf: Vec<&str> = left.split(' ').collect();
            let rf: Vec<&str> = right.split(' ').collect();
            if lf.len() < 6 || rf.len() < 2 {
                return None;
            }
            Some(MountRow {
                path: un(lf[4]),
                fstype: rf[0].to_string(),
                device: un(rf[1]),
                mount_opts: lf[5].to_string(),
                super_opts: rf.get(2).unwrap_or(&"").to_string(),
                dev_id: lf[2].to_string(),
            })
        })
        .collect()
}

fn system_mounts() -> Vec<MountRow> {
    mount_rows(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default())
}

/// One row per filesystem of the given types (the shortest mount path wins).
fn distinct<'a>(rows: &'a [MountRow], types: &[&str]) -> Vec<&'a MountRow> {
    let mut out: Vec<&MountRow> = Vec::new();
    for r in rows.iter().filter(|r| types.contains(&r.fstype.as_str())) {
        match out.iter().position(|o| o.dev_id == r.dev_id) {
            Some(i) if r.path.len() < out[i].path.len() => out[i] = r,
            Some(_) => {}
            None => out.push(r),
        }
    }
    out
}

fn under(path: &str, dir: &str) -> bool {
    path == dir || path.starts_with(&format!("{dir}/"))
}

/// Folders where container runtimes mount a tmpfs per container (secrets,
/// each container's /dev/shm) or per namespace: those belong to the
/// containers, not to the host, and come and go with them.
const RUNTIME_DIRS: &[&str] = &[
    "/run/containerd",
    "/run/docker",
    "/run/containers",
    "/run/crio",
    "/run/k3s",
    "/run/incus",
    "/run/netns",
    "/run/snapd",
    "/run/credentials",
    "/var/lib/docker",
    "/var/lib/containers",
    "/var/lib/kubelet",
    "/var/lib/rancher",
    "/var/lib/lxc",
    "/var/lib/lxd",
    "/var/lib/incus",
    "/var/snap/lxd",
];

/// tmpfs and ramfs keep their files in RAM (and swap).
pub fn is_memory_fs(fstype: &str) -> bool {
    matches!(fstype, "tmpfs" | "ramfs")
}

/// Whether a memory filesystem at `path` is watched (spec MON-11): every
/// writable tmpfs or ramfs of the host, but not read-only ones (they cannot
/// fill), container runtime mounts, or mounts nested in a user's runtime
/// folder (rootless containers). `/run/user/<uid>` itself is watched.
pub fn watch_memory_fs(path: &str, mount_opts: &str) -> bool {
    if mount_opts.split(',').any(|o| o == "ro") {
        return false;
    }
    if RUNTIME_DIRS.iter().any(|d| under(path, d)) {
        return false;
    }
    if let Some(rest) = path.strip_prefix("/run/user/") {
        if rest.contains('/') {
            return false;
        }
    }
    !(path.contains("/containers/storage/") || path.contains("/overlay-containers/"))
}

// ---------------------------------------------------------------------------
// Running tools
// ---------------------------------------------------------------------------

/// Runs one storage tool: `Some(stdout)` when it is installed and ran to
/// the end (any exit status: several print what they know and exit 1),
/// `None` when it is missing, cannot start, or hits its time cap.
pub type Run<'a> = dyn FnMut(&str, &[&str]) -> Option<String> + 'a;

/// The real runner: an installed program, argument vector, 15 s, 4 MiB.
pub fn system_run(tool: &str, args: &[&str]) -> Option<String> {
    crate::util::which(tool)?;
    let o = crate::util::command(tool)
        .args(args)
        .env("LC_ALL", "C")
        .env("LVM_SUPPRESS_FD_WARNINGS", "1")
        .capped_output(Duration::from_secs(15), 4 << 20)
        .ok()?;
    if o.timed_out {
        tracing::debug!("{tool} did not finish in 15 s; skipped");
        return None;
    }
    Some(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The first of `names` that is installed.
fn first_installed(names: &[&'static str]) -> Option<&'static str> {
    names
        .iter()
        .copied()
        .find(|n| crate::util::which(n).is_some())
}

// ---------------------------------------------------------------------------
// Parsers (each tested with the tool's own output)
// ---------------------------------------------------------------------------

/// "1.5G", "900", "12K" (KiB when no unit, as quota tools print blocks).
fn kib_or_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let i = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let n: f64 = s[..i].parse().ok()?;
    let mult = match s[i..].to_ascii_uppercase().trim_end_matches('B') {
        "" | "K" => 1024.0,
        "M" => 1024.0 * 1024.0,
        "G" => 1024.0 * 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "P" => 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((n * mult) as u64)
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Pool {
    pub name: String,
    pub size: u64,
    pub alloc: u64,
    pub cap_pct: f64,
    pub health: String,
    /// From `zpool status -x`: what is wrong, when something is.
    pub detail: String,
}

/// `zpool list -H -p -o name,size,alloc,free,cap,health`.
pub fn parse_zpool_list(text: &str) -> Vec<Pool> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').map(str::trim).collect();
            if f.len() < 6 || f[0].is_empty() {
                return None;
            }
            Some(Pool {
                name: f[0].to_string(),
                size: f[1].parse().unwrap_or(0),
                alloc: f[2].parse().unwrap_or(0),
                cap_pct: f[4].trim_end_matches('%').parse().unwrap_or(0.0),
                health: f[5].to_string(),
                detail: String::new(),
            })
        })
        .collect()
}

/// `zpool status -x`: pool -> "state; status; errors" for each pool listed
/// (none when "all pools are healthy").
pub fn parse_zpool_status(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let mut pool: Option<String> = None;
    let mut field = "";
    let flush = |pool: &mut Option<String>, parts: &mut Vec<String>, out: &mut Vec<_>| {
        if let Some(p) = pool.take() {
            out.push((p, parts.join("; ")));
        }
        parts.clear();
    };
    for line in text.lines() {
        let t = line.trim();
        if let Some(p) = t.strip_prefix("pool:") {
            flush(&mut pool, &mut parts, &mut out);
            pool = Some(p.trim().to_string());
            field = "";
            continue;
        }
        if pool.is_none() {
            continue;
        }
        if let Some((k, v)) = t.split_once(':') {
            if matches!(
                k,
                "state" | "status" | "errors" | "action" | "scan" | "see" | "config"
            ) {
                field = k;
                if matches!(k, "state" | "status" | "errors") && !v.trim().is_empty() {
                    let v = v.trim();
                    if k == "errors" && v.starts_with("No known") {
                        continue;
                    }
                    parts.push(v.to_string());
                }
                continue;
            }
        }
        // Continuation of a wrapped "status:" sentence.
        if field == "status" && !t.is_empty() && line.starts_with(['\t', ' ']) {
            if let Some(last) = parts.last_mut() {
                last.push(' ');
                last.push_str(t);
            }
        }
    }
    flush(&mut pool, &mut parts, &mut out);
    out
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct DevErrors {
    pub mount: String,
    pub device: String,
    /// (counter, value) for each counter above zero.
    pub counters: Vec<(String, u64)>,
}

/// `btrfs device stats <mount>`: devices with any error counter above zero.
pub fn parse_btrfs_stats(mount: &str, text: &str) -> Vec<DevErrors> {
    let mut out: Vec<DevErrors> = Vec::new();
    for l in text.lines() {
        let Some(rest) = l.trim().strip_prefix('[') else {
            continue;
        };
        let Some((dev, tail)) = rest.split_once("].") else {
            continue;
        };
        let mut f = tail.split_whitespace();
        let (Some(name), Some(v)) = (f.next(), f.next().and_then(|v| v.parse::<u64>().ok())) else {
            continue;
        };
        let i = match out.iter().position(|d| d.device == dev) {
            Some(i) => i,
            None => {
                out.push(DevErrors {
                    mount: mount.to_string(),
                    device: dev.to_string(),
                    counters: Vec::new(),
                });
                out.len() - 1
            }
        };
        if v > 0 {
            out[i].counters.push((name.to_string(), v));
        }
    }
    out.retain(|d| !d.counters.is_empty());
    out
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct RaidVolume {
    pub tool: String,
    pub name: String,
    pub state: String,
    pub level: Option<Level>,
    pub detail: String,
}

/// `storcli /call/vall show` (also perccli): one row per virtual drive.
pub fn parse_storcli(tool: &str, text: &str) -> Vec<RaidVolume> {
    let mut out = Vec::new();
    let mut ctl = "0".to_string();
    for l in text.lines() {
        let t = l.trim();
        if let Some(c) = t.strip_prefix("Controller = ") {
            ctl = c.trim().to_string();
            continue;
        }
        let f: Vec<&str> = t.split_whitespace().collect();
        if f.len() < 3 {
            continue;
        }
        let Some((dg, vd)) = f[0].split_once('/') else {
            continue;
        };
        if !(dg.chars().all(|c| c.is_ascii_digit()) && vd.chars().all(|c| c.is_ascii_digit()))
            || !(f[1].starts_with("RAID") || f[1].starts_with("Cac"))
        {
            continue;
        }
        let state = f[2];
        let (level, word) = match state {
            "Optl" => (Level::Ok, "optimal"),
            "Rec" => (Level::Warning, "rebuilding"),
            "Pdgd" => (Level::Critical, "partially degraded"),
            "Dgrd" => (Level::Critical, "degraded"),
            "OfLn" => (Level::Critical, "offline"),
            _ => (Level::Warning, "in an unknown state"),
        };
        out.push(RaidVolume {
            tool: tool.to_string(),
            name: format!("c{ctl}/v{vd}"),
            state: format!("{word} ({state})"),
            level: Some(level),
            detail: format!(
                "{} {}",
                f[1],
                f.get(f.len().saturating_sub(3)..)
                    .map(|x| x.join(" "))
                    .unwrap_or_default()
            ),
        });
    }
    out
}

/// `ssacli ctrl all show config` (HPE Smart Array): one row per logical
/// drive; failed physical drives of the same controller are in its detail.
pub fn parse_ssacli(tool: &str, text: &str) -> Vec<RaidVolume> {
    let mut out: Vec<RaidVolume> = Vec::new();
    let mut ctl = String::new();
    let mut failed: Vec<String> = Vec::new();
    let mut start = 0;
    let finish = |out: &mut Vec<RaidVolume>, start: usize, failed: &mut Vec<String>| {
        if !failed.is_empty() {
            for v in &mut out[start..] {
                v.detail = format!("{}; failed drives: {}", v.detail, failed.join(", "));
            }
        }
        failed.clear();
    };
    for l in text.lines() {
        let t = l.trim();
        if !l.starts_with(' ') && !t.is_empty() && t.contains(" in Slot ") {
            finish(&mut out, start, &mut failed);
            start = out.len();
            ctl = t
                .split(" in Slot ")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .unwrap_or("")
                .to_string();
            continue;
        }
        let inner = |t: &str| -> Option<(String, String)> {
            let (head, rest) = t.split_once(" (")?;
            let body = rest.strip_suffix(')')?;
            let status = body.rsplit(',').next()?.trim().to_string();
            Some((head.to_string(), status))
        };
        if let Some(r) = t.strip_prefix("logicaldrive ") {
            let Some((id, status)) = inner(r) else {
                continue;
            };
            let low = status.to_ascii_lowercase();
            let level = if low == "ok" {
                Level::Ok
            } else if low.starts_with("recovering") || low.contains("rebuild") {
                Level::Warning
            } else {
                Level::Critical
            };
            out.push(RaidVolume {
                tool: tool.to_string(),
                name: format!("slot{ctl}/ld{id}"),
                state: status.clone(),
                level: Some(level),
                detail: r.trim().to_string(),
            });
        } else if let Some(r) = t.strip_prefix("physicaldrive ") {
            if let Some((id, status)) = inner(r) {
                if !status.eq_ignore_ascii_case("ok") {
                    failed.push(format!("{id} {status}"));
                }
            }
        }
    }
    finish(&mut out, start, &mut failed);
    out
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Quota {
    /// Mount point.
    pub fs: String,
    /// user, group or project.
    pub kind: String,
    pub name: String,
    pub used: u64,
    pub soft: u64,
    pub hard: u64,
    pub files: u64,
    pub files_soft: u64,
    pub files_hard: u64,
}

impl Quota {
    /// Share of the hard limit used (space or files, the higher), if any.
    pub fn hard_pct(&self) -> Option<f64> {
        let p = |u: u64, h: u64| (h > 0).then(|| u as f64 * 100.0 / h as f64);
        match (p(self.used, self.hard), p(self.files, self.files_hard)) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
    pub fn over_soft(&self) -> bool {
        (self.soft > 0 && self.used > self.soft)
            || (self.files_soft > 0 && self.files > self.files_soft)
    }
    fn limited(&self) -> bool {
        self.soft > 0 || self.hard > 0 || self.files_soft > 0 || self.files_hard > 0
    }
    /// "user alice" (a user is named alone in alert keys).
    fn who(&self) -> String {
        format!("{} {}", self.kind, self.name)
    }
    pub fn key(&self) -> String {
        if self.kind == "user" {
            format!("quota:{}:{}", self.fs, self.name)
        } else {
            format!("quota:{}:{}:{}", self.fs, self.kind, self.name)
        }
    }
}

/// `repquota -a [-u|-g|-P] [-p]`: rows with a limit. `mount_of` maps the
/// reported device to its mount point.
pub fn parse_repquota(text: &str, mount_of: &dyn Fn(&str) -> String) -> Vec<Quota> {
    let mut out = Vec::new();
    let mut fs = String::new();
    let mut kind = String::new();
    let mut in_rows = false;
    for l in text.lines() {
        let t = l.trim();
        if let Some(r) = t.strip_prefix("*** Report for ") {
            // "user quotas on device /dev/sda1"
            kind = r.split_whitespace().next().unwrap_or("user").to_string();
            let dev = r.rsplit(" device ").next().unwrap_or("").trim();
            fs = mount_of(dev);
            in_rows = false;
            continue;
        }
        if t.starts_with("---") {
            in_rows = true;
            continue;
        }
        if !in_rows || t.is_empty() {
            in_rows = in_rows && !t.is_empty();
            continue;
        }
        let f: Vec<&str> = t.split_whitespace().collect();
        if f.len() < 5 || !f[1].chars().all(|c| c == '+' || c == '-') {
            continue;
        }
        let nums: Vec<u64> = f[2..].iter().filter_map(|x| kib_or_size(x)).collect();
        // Raw grace (-p) prints every grace as a number: 8 numbers.
        // Otherwise grace is a word ("6days", "none") or absent: 6 numbers.
        let (b, i) = match nums.len() {
            8 => ([nums[0], nums[1], nums[2]], [nums[4], nums[5], nums[6]]),
            6 | 7 => ([nums[0], nums[1], nums[2]], [nums[3], nums[4], nums[5]]),
            _ => continue,
        };
        // File counts are plain numbers, not KiB.
        let unk = |x: u64| x / 1024;
        let q = Quota {
            fs: fs.clone(),
            kind: kind.clone(),
            name: f[0].to_string(),
            used: b[0],
            soft: b[1],
            hard: b[2],
            files: unk(i[0]),
            files_soft: unk(i[1]),
            files_hard: unk(i[2]),
        };
        if q.limited() {
            out.push(q);
        }
    }
    out
}

/// `xfs_quota -x -c 'report -u -g -p -b'` (or `report -h`): rows with a limit.
pub fn parse_xfs_quota(text: &str) -> Vec<Quota> {
    let mut out = Vec::new();
    let mut fs = String::new();
    let mut kind = String::new();
    let mut in_rows = false;
    for l in text.lines() {
        let t = l.trim();
        for k in ["User", "Group", "Project"] {
            if let Some(r) = t.strip_prefix(&format!("{k} quota on ")) {
                kind = k.to_ascii_lowercase();
                fs = match r.rfind(" (") {
                    Some(i) => r[..i].to_string(),
                    None => r.to_string(),
                };
                in_rows = false;
            }
        }
        if t.starts_with("----") {
            in_rows = true;
            continue;
        }
        if t.is_empty() {
            in_rows = false;
            continue;
        }
        if !in_rows {
            continue;
        }
        let f: Vec<&str> = t.split_whitespace().collect();
        if f.len() < 4 {
            continue;
        }
        let (Some(used), Some(soft), Some(hard)) =
            (kib_or_size(f[1]), kib_or_size(f[2]), kib_or_size(f[3]))
        else {
            continue;
        };
        let q = Quota {
            fs: fs.clone(),
            kind: kind.clone(),
            name: f[0].to_string(),
            used,
            soft,
            hard,
            ..Default::default()
        };
        if q.limited() {
            out.push(q);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Snapshot {
    /// btrfs, zfs or lvm.
    pub kind: String,
    /// Where it lives: a mount point, a dataset, or vg/origin.
    pub of: String,
    pub name: String,
    /// Space it holds (btrfs exclusive, ZFS used, LVM copy-on-write in use).
    pub bytes: Option<u64>,
    pub created: String,
}

/// `btrfs subvolume list -s <mount>`: (subvolume id, path, created).
pub fn parse_btrfs_snapshots(text: &str) -> Vec<(u64, String, String)> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let at = |k: &str| f.iter().position(|x| *x == k);
            let id = f.get(at("ID")? + 1)?.parse().ok()?;
            let path = l.split(" path ").nth(1)?.trim().to_string();
            let created = at("otime")
                .map(|i| {
                    f[i + 1..]
                        .iter()
                        .take(2)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            Some((id, path, created))
        })
        .collect()
}

/// `btrfs qgroup show --raw <mount>`: subvolume id -> exclusive bytes.
pub fn parse_btrfs_qgroups(text: &str) -> Vec<(u64, u64)> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let id = f.first()?.strip_prefix("0/")?.parse().ok()?;
            let excl = f.get(2)?.parse().ok()?;
            Some((id, excl))
        })
        .collect()
}

/// `zfs list -H -p -t snapshot -o name,used,creation`.
pub fn parse_zfs_snapshots(text: &str) -> Vec<Snapshot> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').map(str::trim).collect();
            let (ds, snap) = f.first()?.split_once('@')?;
            Some(Snapshot {
                kind: "zfs".into(),
                of: ds.to_string(),
                name: format!("{ds}@{snap}"),
                bytes: f.get(1).and_then(|v| v.parse().ok()),
                created: f
                    .get(2)
                    .and_then(|v| v.parse::<i64>().ok())
                    .map(|t| match crate::util::ago(t).as_str() {
                        "now" => "just now".to_string(),
                        a => format!("{a} ago"),
                    })
                    .unwrap_or_else(|| f.get(2).unwrap_or(&"").to_string()),
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ThinPool {
    pub vg: String,
    pub lv: String,
    pub size: u64,
    pub data_pct: f64,
    pub meta_pct: f64,
}

/// `lvs --reportformat json --units b --nosuffix -o
/// vg_name,lv_name,lv_attr,lv_size,data_percent,metadata_percent,origin`:
/// thin pools and snapshots.
pub fn parse_lvs(text: &str) -> (Vec<ThinPool>, Vec<Snapshot>) {
    let mut pools = Vec::new();
    let mut snaps = Vec::new();
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return (pools, snaps);
    };
    let rows = v["report"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|r| r["lv"].as_array().into_iter().flatten());
    for r in rows {
        let s = |k: &str| r[k].as_str().unwrap_or("").trim().to_string();
        let num = |k: &str| s(k).parse::<f64>().ok();
        let (vg, lv, attr, origin) = (s("vg_name"), s("lv_name"), s("lv_attr"), s("origin"));
        let size = s("lv_size").parse::<u64>().unwrap_or(0);
        match attr.chars().next() {
            Some('t') => pools.push(ThinPool {
                vg,
                lv,
                size,
                data_pct: num("data_percent").unwrap_or(0.0),
                meta_pct: num("metadata_percent").unwrap_or(0.0),
            }),
            // Classic snapshot ('S': invalid, it overflowed), or a thin
            // volume made from another.
            Some('s') | Some('S') | Some('V') if !origin.is_empty() => {
                let cow = num("data_percent").filter(|_| !attr.starts_with('V'));
                snaps.push(Snapshot {
                    kind: "lvm".into(),
                    of: format!("{vg}/{origin}"),
                    name: format!("{vg}/{lv}"),
                    bytes: cow.map(|p| (size as f64 * p / 100.0) as u64),
                    created: if attr.starts_with('S') {
                        "invalid: it overflowed".into()
                    } else {
                        String::new()
                    },
                })
            }
            _ => {}
        }
    }
    (pools, snaps)
}

/// The device-mapper path of an LV: dashes in names are doubled.
fn mapper_path(vg: &str, lv: &str) -> String {
    format!(
        "/dev/mapper/{}-{}",
        vg.replace('-', "--"),
        lv.replace('-', "--")
    )
}

/// How to install a package on this distribution, from /etc/os-release.
pub fn install_hint(os_release: &str, pkg: &str) -> String {
    let field = |k: &str| {
        os_release
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .unwrap_or("")
            .trim_matches('"')
            .to_ascii_lowercase()
    };
    let ids = format!("{} {}", field("ID"), field("ID_LIKE"));
    let has = |w: &str| ids.split_whitespace().any(|x| x == w);
    if has("debian") || has("ubuntu") {
        format!("apt install {pkg}")
    } else if has("fedora")
        || has("rhel")
        || has("centos")
        || has("rocky")
        || has("almalinux")
        || has("amzn")
    {
        format!("dnf install {pkg}")
    } else if has("suse") || has("opensuse") || has("sles") {
        format!("zypper install {pkg}")
    } else if has("arch") {
        format!("pacman -S {pkg}")
    } else if has("alpine") {
        format!("apk add {pkg}")
    } else {
        format!("install the {pkg} package")
    }
}

/// Reserved blocks of an ext2/3/4 filesystem, from its usage.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Reserved {
    pub mount: String,
    pub device: String,
    pub bytes: u64,
    pub pct: f64,
}

impl Reserved {
    pub fn from_usage(mount: &str, device: &str, u: &crate::sentinel::Usage) -> Option<Reserved> {
        let bytes = u.total.saturating_sub(u.used).saturating_sub(u.avail);
        (bytes > 0 && u.total > 0).then(|| Reserved {
            mount: mount.to_string(),
            device: device.to_string(),
            bytes,
            pct: bytes as f64 * 100.0 / u.total as f64,
        })
    }

    /// "5% reserved for root: 12 GiB", and advice (never run by dux).
    pub fn lines(&self) -> Vec<String> {
        let mut v = vec![format!(
            "{:.0}% reserved for root on {}: {}",
            self.pct,
            self.mount,
            human(self.bytes as i64)
        )];
        if self.pct > 1.5 {
            let back = self.bytes as f64 * (self.pct - 1.0) / self.pct;
            v.push(format!(
                "on a data disk, `tune2fs -m 1 {}` gives {} back to users; keep the reserve on / and /var",
                self.device,
                human(back as i64)
            ));
        }
        v
    }
}

// ---------------------------------------------------------------------------
// Collecting
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub pools: Vec<Pool>,
    pub btrfs_errors: Vec<DevErrors>,
    pub raid: Vec<RaidVolume>,
    pub quotas: Vec<Quota>,
    pub snapshots: Vec<Snapshot>,
    /// btrfs filesystems whose snapshot sizes are unknown (quotas off).
    pub sizes_unknown: Vec<String>,
    pub thin_pools: Vec<ThinPool>,
    pub reserved: Vec<Reserved>,
    /// ramfs mounts and the RAM their files hold (no size limit).
    pub ramfs: Vec<(String, u64)>,
    /// Checks that could not run and how to make them run.
    pub notes: Vec<String>,
}

/// What to collect: the sentinel skips snapshot lists and reserved blocks.
#[derive(Clone, Copy, Debug)]
pub struct Want {
    pub health: bool,
    pub quotas: bool,
    pub snapshots: bool,
    pub reserved: bool,
}

impl Want {
    pub const ALL: Want = Want {
        health: true,
        quotas: true,
        snapshots: true,
        reserved: true,
    };
}

/// Collect from the real system (tools as installed, mounts from /proc).
pub fn collect(want: Want) -> Report {
    let rows = system_mounts();
    let mut r = collect_with(&rows, want, &mut system_run, &mut |m| {
        crate::sentinel::statvfs(m).ok()
    });
    if want.health {
        // ramfs has no size to compare with: say how much RAM it holds.
        for m in distinct(&rows, &["ramfs"]) {
            if !watch_memory_fs(&m.path, &m.mount_opts) {
                continue;
            }
            if let Some(b) = quick_size(&m.path, Duration::from_secs(5)) {
                r.ramfs.push((m.path.clone(), b));
            }
        }
        let disks = crate::probes::physical_disks();
        if !disks.is_empty() && crate::util::which("smartctl").is_none() {
            let os = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
            r.notes.push(format!(
                "SMART is not checked: smartctl is not installed ({})",
                install_hint(&os, "smartmontools")
            ));
        }
    }
    r
}

/// `collect` with given mounts, tool runner and usage reader (tests).
pub fn collect_with(
    rows: &[MountRow],
    want: Want,
    run: &mut Run<'_>,
    usage: &mut dyn FnMut(&str) -> Option<crate::sentinel::Usage>,
) -> Report {
    let mut r = Report::default();
    let zfs = rows.iter().any(|m| m.fstype == "zfs");
    let btrfs = distinct(rows, &["btrfs"]);
    if want.health {
        if zfs {
            if let Some(t) = run(
                "zpool",
                &["list", "-H", "-p", "-o", "name,size,alloc,free,cap,health"],
            ) {
                r.pools = parse_zpool_list(&t);
            }
            if !r.pools.is_empty() {
                if let Some(t) = run("zpool", &["status", "-x"]) {
                    for (p, d) in parse_zpool_status(&t) {
                        if let Some(pool) = r.pools.iter_mut().find(|x| x.name == p) {
                            pool.detail = d;
                        }
                    }
                }
            }
        }
        for m in &btrfs {
            if let Some(t) = run("btrfs", &["device", "stats", &m.path]) {
                r.btrfs_errors.extend(parse_btrfs_stats(&m.path, &t));
            }
        }
        r.raid = hw_raid(run);
    }
    if want.health || want.snapshots {
        let lvs = run(
            "lvs",
            &[
                "--reportformat",
                "json",
                "--units",
                "b",
                "--nosuffix",
                "-o",
                "vg_name,lv_name,lv_attr,lv_size,data_percent,metadata_percent,origin",
            ],
        );
        if let Some(t) = lvs {
            let (pools, snaps) = parse_lvs(&t);
            r.thin_pools = pools;
            if want.snapshots {
                r.snapshots.extend(snaps);
            }
        }
    }
    if want.quotas {
        r.quotas = quotas(rows, run);
    }
    if want.snapshots {
        for m in &btrfs {
            let (snaps, known) = btrfs_snapshots(m, run);
            if !snaps.is_empty() && !known {
                r.sizes_unknown.push(m.path.clone());
            }
            r.snapshots.extend(snaps);
        }
        if zfs {
            if let Some(t) = run(
                "zfs",
                &[
                    "list",
                    "-H",
                    "-p",
                    "-t",
                    "snapshot",
                    "-o",
                    "name,used,creation",
                ],
            ) {
                r.snapshots.extend(parse_zfs_snapshots(&t));
            }
        }
    }
    if want.reserved {
        for m in distinct(rows, &["ext2", "ext3", "ext4"]) {
            if let Some(res) =
                usage(&m.path).and_then(|u| Reserved::from_usage(&m.path, &m.device, &u))
            {
                r.reserved.push(res);
            }
        }
    }
    r
}

fn hw_raid(run: &mut Run<'_>) -> Vec<RaidVolume> {
    let mut out = Vec::new();
    for family in [&["storcli64", "storcli"][..], &["perccli64", "perccli"][..]] {
        if let Some(tool) = first_installed(family) {
            if let Some(t) = run(tool, &["/call/vall", "show"]) {
                out.extend(parse_storcli(tool, &t));
            }
        }
    }
    if let Some(tool) = first_installed(&["ssacli", "hpssacli"]) {
        if let Some(t) = run(tool, &["ctrl", "all", "show", "config"]) {
            out.extend(parse_ssacli(tool, &t));
        }
    }
    out
}

fn quotas(rows: &[MountRow], run: &mut Run<'_>) -> Vec<Quota> {
    let mut out = Vec::new();
    let mount_of = |dev: &str| {
        rows.iter()
            .filter(|m| m.device == dev)
            .min_by_key(|m| m.path.len())
            .map(|m| m.path.clone())
            .unwrap_or_else(|| dev.to_string())
    };
    // ext2/3/4 (and others the quota tools know): only where repquota is.
    if rows.iter().any(|m| m.fstype.starts_with("ext")) {
        for kind in ["-u", "-g", "-P"] {
            if let Some(t) = run("repquota", &["-a", kind, "-p"]) {
                out.extend(parse_repquota(&t, &mount_of));
            }
        }
    }
    // XFS: only where a filesystem is mounted with quotas on.
    if rows
        .iter()
        .any(|m| m.fstype == "xfs" && m.super_opts.contains("quota"))
    {
        if let Some(t) = run("xfs_quota", &["-x", "-c", "report -u -g -p -b"]) {
            out.extend(parse_xfs_quota(&t));
        }
    }
    out
}

/// Snapshots of one btrfs filesystem, and whether their sizes are known.
fn btrfs_snapshots(m: &MountRow, run: &mut Run<'_>) -> (Vec<Snapshot>, bool) {
    let Some(t) = run("btrfs", &["subvolume", "list", "-s", &m.path]) else {
        return (Vec::new(), false);
    };
    let list = parse_btrfs_snapshots(&t);
    if list.is_empty() {
        return (Vec::new(), true);
    }
    let sizes = run("btrfs", &["qgroup", "show", "--raw", &m.path])
        .map(|t| parse_btrfs_qgroups(&t))
        .unwrap_or_default();
    let known = !sizes.is_empty();
    let snaps = list
        .into_iter()
        .map(|(id, path, created)| Snapshot {
            kind: "btrfs".into(),
            of: m.path.clone(),
            name: path,
            bytes: sizes.iter().find(|(i, _)| *i == id).map(|(_, b)| *b),
            created,
        })
        .collect();
    (snaps, known)
}

/// Bytes in files under `path` (one filesystem), or None when the walk does
/// not finish in `budget`.
fn quick_size(path: &str, budget: Duration) -> Option<u64> {
    let (tx, rx) = std::sync::mpsc::channel();
    let p = path.to_string();
    crate::util::spawn_named("dux-memfs", move || {
        let r = top_sizes(&p, Instant::now() + budget, 1_000_000);
        let _ = tx.send(r.map(|t| t.total));
    })
    .ok()?;
    rx.recv_timeout(budget + Duration::from_secs(1))
        .ok()
        .flatten()
}

// ---------------------------------------------------------------------------
// Alerts
// ---------------------------------------------------------------------------

/// Alert levels for what `collect` found. `warn`/`crit`: the disk levels
/// (thin pools, ZFS pool capacity); `quota_pct`: None turns quota alerts off.
pub fn findings(r: &Report, warn: f64, crit: f64, quota_pct: Option<f64>) -> Vec<Finding> {
    let mut out = Vec::new();
    let by_pct = |p: f64| {
        if p >= crit {
            Level::Critical
        } else if p >= warn {
            Level::Warning
        } else {
            Level::Ok
        }
    };
    for p in &r.pools {
        let health = match p.health.as_str() {
            "ONLINE" => Level::Ok,
            "OFFLINE" => Level::Warning,
            _ => Level::Critical,
        };
        let errors = p.detail.contains("data errors") || p.detail.contains("unrecoverable error");
        let level =
            health
                .max(by_pct(p.cap_pct))
                .max(if errors { Level::Warning } else { Level::Ok });
        let what = if health != Level::Ok {
            format!("ZFS pool {} is {}", p.name, p.health)
        } else if errors {
            format!("ZFS pool {} reports errors", p.name)
        } else if level != Level::Ok {
            format!("ZFS pool {} is {:.0}% full", p.name, p.cap_pct)
        } else {
            format!(
                "ZFS pool {} is healthy again ({:.0}% full)",
                p.name, p.cap_pct
            )
        };
        out.push(Finding {
            key: format!("zpool:{}", p.name),
            level,
            value: p.cap_pct,
            title: what,
            body: format!(
                "{} of {} used ({:.0}%), health {}{}",
                human(p.alloc as i64),
                human(p.size as i64),
                p.cap_pct,
                p.health,
                if p.detail.is_empty() {
                    String::new()
                } else {
                    format!(". {}", p.detail)
                }
            ) + if health != Level::Ok {
                ". Run `zpool status -v` and replace the failed device"
            } else {
                ""
            },
        });
    }
    for d in &r.btrfs_errors {
        let n: u64 = d.counters.iter().map(|(_, v)| v).sum();
        out.push(Finding {
            key: format!("btrfs:{}", d.device),
            level: Level::Critical,
            value: n as f64,
            title: format!("btrfs device {} has recorded {n} errors", d.device),
            body: format!(
                "{} on {}. Check the disk (SMART) and run `btrfs scrub start {}`; the counters stay until reset with `btrfs device stats -z`",
                d.counters
                    .iter()
                    .map(|(k, v)| format!("{k} {v}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                d.mount,
                d.mount
            ),
        });
    }
    for v in &r.raid {
        let Some(level) = v.level else { continue };
        out.push(Finding {
            key: format!("hwraid:{}:{}", v.tool, v.name),
            level,
            value: 0.0,
            title: if level == Level::Ok {
                format!("RAID volume {} is optimal again", v.name)
            } else {
                format!("RAID volume {} is {}", v.name, v.state)
            },
            body: format!("{}: {}", v.tool, v.detail),
        });
    }
    for t in &r.thin_pools {
        let pct = t.data_pct.max(t.meta_pct);
        let level = by_pct(pct);
        let which = if t.meta_pct > t.data_pct {
            "metadata"
        } else {
            "data"
        };
        out.push(Finding {
            key: format!("thinpool:{}/{}", t.vg, t.lv),
            level,
            value: pct,
            title: if level == Level::Ok {
                format!("LVM thin pool {}/{} is back to {pct:.0}%", t.vg, t.lv)
            } else {
                format!("LVM thin pool {}/{} {which} is {pct:.0}% full", t.vg, t.lv)
            },
            body: format!(
                "data {:.1}%, metadata {:.1}% of {}. A full thin pool stops writes on every volume in it: extend it (lvextend) or remove unused thin snapshots",
                t.data_pct,
                t.meta_pct,
                human(t.size as i64)
            ),
        });
    }
    if let Some(qp) = quota_pct {
        for q in &r.quotas {
            let Some(p) = q.hard_pct() else { continue };
            let level = if p >= 100.0 {
                Level::Critical
            } else if p >= qp {
                Level::Warning
            } else {
                Level::Ok
            };
            out.push(Finding {
                key: q.key(),
                level,
                value: p,
                title: if level == Level::Ok {
                    format!("{} on {} is back to {p:.0}% of its quota", q.who(), q.fs)
                } else {
                    format!("{} on {} is at {p:.0}% of its hard quota", q.who(), q.fs)
                },
                body: quota_line(q),
            });
        }
    }
    let ram = mem_total();
    for (path, b) in &r.ramfs {
        if ram == 0 {
            break;
        }
        let p = *b as f64 * 100.0 / ram as f64;
        out.push(Finding {
            key: format!("ramfs:{path}"),
            level: if p >= 50.0 {
                Level::Critical
            } else if p >= 25.0 {
                Level::Warning
            } else {
                Level::Ok
            },
            value: p,
            title: format!(
                "{path} (ramfs in RAM) holds {} ({p:.0}% of RAM)",
                human(*b as i64)
            ),
            body:
                "ramfs has no size limit: it grows until memory runs out, and is emptied on reboot"
                    .into(),
        });
    }
    out
}

fn mem_total() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        })
        .map_or(0, |k| k * 1024)
}

fn quota_line(q: &Quota) -> String {
    let lim = |soft: u64, hard: u64, f: &dyn Fn(u64) -> String| {
        let mut v = Vec::new();
        if soft > 0 {
            v.push(format!("soft {}", f(soft)));
        }
        if hard > 0 {
            v.push(format!("hard {}", f(hard)));
        }
        v.join(", ")
    };
    let bytes = |b: u64| human(b as i64);
    let count = |n: u64| n.to_string();
    let mut parts = Vec::new();
    if q.soft > 0 || q.hard > 0 {
        parts.push(format!(
            "{} used ({})",
            bytes(q.used),
            lim(q.soft, q.hard, &bytes)
        ));
    }
    if q.files_soft > 0 || q.files_hard > 0 {
        parts.push(format!(
            "{} files ({})",
            q.files,
            lim(q.files_soft, q.files_hard, &count)
        ));
    }
    let mut s = parts.join("; ");
    if q.over_soft() {
        s.push_str("; over the soft limit (writes stop when its grace time ends)");
    }
    s
}

// ---------------------------------------------------------------------------
// Reports: doctor, where, --json
// ---------------------------------------------------------------------------

/// Snapshot summary lines for one filesystem (`mount`, its device).
fn snapshot_lines(r: &Report, m: &MountRow) -> Vec<String> {
    let lvm_of = |of: &str| {
        of.split_once('/').is_some_and(|(vg, lv)| {
            m.device == mapper_path(vg, lv) || m.device == format!("/dev/{vg}/{lv}")
        })
    };
    let mine: Vec<&Snapshot> = r
        .snapshots
        .iter()
        .filter(|s| match s.kind.as_str() {
            "btrfs" => s.of == m.path,
            "zfs" => s.of == m.device,
            "lvm" => lvm_of(&s.of),
            _ => false,
        })
        .collect();
    if mine.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for kind in ["btrfs", "zfs", "lvm"] {
        let mut v: Vec<&&Snapshot> = mine.iter().filter(|s| s.kind == kind).collect();
        if v.is_empty() {
            continue;
        }
        v.sort_by_key(|s| std::cmp::Reverse(s.bytes.unwrap_or(0)));
        let known: u64 = v.iter().filter_map(|s| s.bytes).sum();
        let size = if v.iter().all(|s| s.bytes.is_none()) {
            if kind == "btrfs" {
                "size unknown (btrfs quotas are off)".to_string()
            } else {
                "size unknown".to_string()
            }
        } else {
            human(known as i64)
        };
        let label = match kind {
            "btrfs" => "btrfs snapshots",
            "zfs" => "ZFS snapshots",
            _ => "LVM snapshots (they use volume group space, not this filesystem)",
        };
        out.push(format!("{label}: {}, {size}", v.len()));
        for s in v.iter().take(5) {
            let mut l = format!(
                "  {:>10}  {}",
                s.bytes
                    .map(|b| human(b as i64))
                    .unwrap_or_else(|| "?".into()),
                s.name
            );
            if !s.created.is_empty() {
                l.push_str(&format!("  ({})", s.created));
            }
            out.push(l);
        }
        if v.len() > 5 {
            out.push(format!("  ... {} more", v.len() - 5));
        }
    }
    out.push("dux only reports snapshots; remove old ones with your snapshot tool".into());
    out
}

/// Lines that explain why `mount` uses more than its files add up to:
/// its snapshots and reserved blocks. Empty when none is known. Runs only
/// the tools that matter for that filesystem.
pub fn explain_gap(mount: &str) -> Vec<String> {
    let rows = system_mounts();
    let Some(m) = rows.iter().rev().find(|r| r.path == mount).cloned() else {
        return Vec::new();
    };
    let only = vec![m.clone()];
    let want = Want {
        health: false,
        quotas: false,
        snapshots: true,
        reserved: true,
    };
    let mut lvm_too = |tool: &str, args: &[&str]| -> Option<String> {
        // lvs only when the filesystem is on device-mapper.
        if tool == "lvs" && !m.device.starts_with("/dev/mapper/") {
            return None;
        }
        system_run(tool, args)
    };
    let r = collect_with(&only, want, &mut lvm_too, &mut |p| {
        crate::sentinel::statvfs(p).ok()
    });
    gap_lines(&r, &m)
}

/// `explain_gap` from a collected report.
pub fn gap_lines(r: &Report, m: &MountRow) -> Vec<String> {
    let mut out = snapshot_lines(r, m);
    if let Some(res) = r.reserved.iter().find(|x| x.mount == m.path) {
        out.extend(res.lines());
    }
    out
}

/// The STORAGE lines of `dux doctor` for the filesystem at `mount`: host
/// storage health, quotas near or over a limit, this filesystem's
/// snapshots and reserved blocks, and checks that could not run.
pub fn doctor_lines(r: &Report, mount: &str, quota_pct: f64) -> Vec<String> {
    let mut out = Vec::new();
    for p in &r.pools {
        let mut l = format!(
            "ZFS pool {}: {}, {:.0}% used ({} of {})",
            p.name,
            p.health,
            p.cap_pct,
            human(p.alloc as i64),
            human(p.size as i64)
        );
        if !p.detail.is_empty() {
            l.push_str(&format!("; {}", p.detail));
        }
        out.push(l);
    }
    for d in &r.btrfs_errors {
        out.push(format!(
            "btrfs device {} ({}): {}",
            d.device,
            d.mount,
            d.counters
                .iter()
                .map(|(k, v)| format!("{k} {v}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for v in &r.raid {
        out.push(format!("RAID volume {} ({}): {}", v.name, v.tool, v.state));
    }
    for t in &r.thin_pools {
        out.push(format!(
            "LVM thin pool {}/{}: data {:.0}%, metadata {:.0}% of {}",
            t.vg,
            t.lv,
            t.data_pct,
            t.meta_pct,
            human(t.size as i64)
        ));
    }
    let mut near: Vec<&Quota> = r
        .quotas
        .iter()
        .filter(|q| q.over_soft() || q.hard_pct().is_some_and(|p| p >= quota_pct))
        .collect();
    near.sort_by(|a, b| {
        b.hard_pct()
            .unwrap_or(0.0)
            .total_cmp(&a.hard_pct().unwrap_or(0.0))
    });
    for q in near.iter().take(10) {
        out.push(format!("quota: {} on {}: {}", q.who(), q.fs, quota_line(q)));
    }
    if near.len() > 10 {
        out.push(format!(
            "quota: ... {} more near or over a limit",
            near.len() - 10
        ));
    }
    for (p, b) in &r.ramfs {
        out.push(format!(
            "{p} (ramfs in RAM, no size limit) holds {}",
            human(*b as i64)
        ));
    }
    let rows = system_mounts();
    if let Some(m) = rows.iter().rev().find(|x| x.path == mount) {
        out.extend(gap_lines(r, m));
    }
    out.extend(r.notes.iter().cloned());
    out
}

pub fn to_json(r: &Report) -> Value {
    json!({
        "zfs_pools": r.pools.iter().map(|p| json!({
            "name": p.name, "size": p.size, "alloc": p.alloc,
            "capacity_pct": p.cap_pct, "health": p.health, "detail": p.detail,
        })).collect::<Vec<_>>(),
        "btrfs_device_errors": r.btrfs_errors.iter().map(|d| json!({
            "mount": d.mount, "device": d.device,
            "counters": d.counters.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
        })).collect::<Vec<_>>(),
        "raid_volumes": r.raid.iter().map(|v| json!({
            "tool": v.tool, "name": v.name, "state": v.state,
            "severity": v.level.map(|l| match l { Level::Ok => "ok", Level::Warning => "warning", Level::Critical => "critical" }),
        })).collect::<Vec<_>>(),
        "quotas": r.quotas.iter().map(|q| json!({
            "filesystem": q.fs, "kind": q.kind, "name": q.name,
            "used": q.used, "soft": q.soft, "hard": q.hard,
            "files": q.files, "files_soft": q.files_soft, "files_hard": q.files_hard,
            "hard_pct": q.hard_pct(), "over_soft": q.over_soft(),
        })).collect::<Vec<_>>(),
        "snapshots": r.snapshots.iter().map(|s| json!({
            "kind": s.kind, "of": s.of, "name": s.name, "bytes": s.bytes, "created": s.created,
        })).collect::<Vec<_>>(),
        "snapshot_sizes_unknown": r.sizes_unknown,
        "thin_pools": r.thin_pools.iter().map(|t| json!({
            "vg": t.vg, "lv": t.lv, "size": t.size, "data_pct": t.data_pct, "metadata_pct": t.meta_pct,
        })).collect::<Vec<_>>(),
        "reserved": r.reserved.iter().map(|x| json!({
            "mount": x.mount, "device": x.device, "bytes": x.bytes, "pct": x.pct,
        })).collect::<Vec<_>>(),
        "ramfs": r.ramfs.iter().map(|(p, b)| json!({"mount": p, "bytes": b})).collect::<Vec<_>>(),
        "notes": r.notes,
    })
}

// ---------------------------------------------------------------------------
// Network shares: a short, time-boxed look at the top level
// ---------------------------------------------------------------------------

/// A first-level entry: name, bytes, and its own entries (name, bytes).
pub type TopEntry = (String, u64, Vec<(String, u64)>);

/// Sizes under a folder by its first two levels.
#[derive(Debug, Default)]
pub struct TopSizes {
    pub total: u64,
    /// (name, bytes, children (name, bytes)).
    pub top: Vec<TopEntry>,
    /// The walk stopped at its time or entry budget: sizes are lower bounds.
    pub partial: bool,
}

/// Bytes under `root` (one filesystem, links not followed) by first- and
/// second-level entry, until `deadline` or `max_entries`.
pub fn top_sizes(root: &str, deadline: Instant, max_entries: usize) -> Option<TopSizes> {
    use std::os::unix::fs::MetadataExt;
    let dev = std::fs::symlink_metadata(root).ok()?.dev();
    let mut out = TopSizes::default();
    let mut seen = 0usize;
    // Depth-first; each item: (path, top index, child index).
    let mut stack: Vec<(std::path::PathBuf, Option<usize>, Option<usize>)> =
        vec![(std::path::PathBuf::from(root), None, None)];
    while let Some((dir, ti, ci)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > max_entries || Instant::now() >= deadline {
                out.partial = true;
                return Some(out);
            }
            let Ok(md) = e.metadata() else { continue };
            let bytes = md.blocks() * 512;
            let (t, c) = match (ti, ci) {
                (None, _) => {
                    out.top
                        .push((e.file_name().to_string_lossy().into_owned(), 0, Vec::new()));
                    (Some(out.top.len() - 1), None)
                }
                (Some(t), None) => {
                    out.top[t]
                        .2
                        .push((e.file_name().to_string_lossy().into_owned(), 0));
                    (Some(t), Some(out.top[t].2.len() - 1))
                }
                (t, c) => (t, c),
            };
            out.total += bytes;
            if let Some(t) = t {
                out.top[t].1 += bytes;
                if let Some(c) = c {
                    out.top[t].2[c].1 += bytes;
                }
            }
            if md.is_dir() && md.dev() == dev {
                stack.push((e.path(), t, c));
            }
        }
    }
    Some(out)
}

/// Network shares being looked at now (a hung server keeps its look here).
static REMOTE_IN_FLIGHT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// What fills a network share, for its space alert: the biggest first- and
/// second-level folders, from a walk of at most `budget`. A server that
/// does not answer in time is left alone (one waiting look per share).
pub fn remote_top(path: &str, budget: Duration) -> String {
    {
        let mut f = REMOTE_IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if f.iter().any(|p| p == path) {
            return ". Its folders are not listed: an earlier look at it is still waiting".into();
        }
        f.push(path.to_string());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let p = path.to_string();
    let started = crate::util::spawn_named("dux-remote", move || {
        let r = top_sizes(&p, Instant::now() + budget, 200_000);
        REMOTE_IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|x| x != &p);
        let _ = tx.send(r);
    });
    if started.is_err() {
        REMOTE_IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|x| x != path);
        return String::new();
    }
    match rx.recv_timeout(budget + Duration::from_secs(2)) {
        Ok(Some(t)) => remote_text(path, &t),
        Ok(None) => String::new(),
        Err(_) => format!(
            ". Its folders are not listed: the server did not answer within {} s",
            budget.as_secs()
        ),
    }
}

fn remote_text(path: &str, t: &TopSizes) -> String {
    let mut top: Vec<&TopEntry> = t.top.iter().filter(|x| x.1 > 0).collect();
    if top.is_empty() {
        return String::new();
    }
    top.sort_by_key(|x| std::cmp::Reverse(x.1));
    let base = path.trim_end_matches('/');
    let at_least = if t.partial { "at least " } else { "" };
    let list: Vec<String> = top
        .iter()
        .take(5)
        .map(|(n, b, _)| format!("{base}/{n} {at_least}{}", human(*b as i64)))
        .collect();
    let mut s = format!(". Biggest in {path}: {}", list.join(", "));
    let (n, _, kids) = top[0];
    if let Some((k, b)) = kids.iter().max_by_key(|(_, b)| *b).filter(|(_, b)| *b > 0) {
        s.push_str(&format!(
            "; inside {base}/{n} the biggest is {k} {at_least}{}",
            human(*b as i64)
        ));
    }
    if t.partial {
        s.push_str(" (a short look, not a full walk)");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn memory_filesystems_watched_and_skipped() {
        for p in [
            "/tmp",
            "/run",
            "/dev/shm",
            "/var/tmp",
            "/run/lock",
            "/run/user/1000",
            "/tmp/build",
            "/srv/cache",
        ] {
            assert!(watch_memory_fs(p, "rw,nosuid"), "{p}");
        }
        for p in [
            "/run/containerd/io.containerd.grpc.v1.cri/sandboxes/abc/shm",
            "/var/lib/docker/containers/abc/mounts/shm",
            "/var/lib/kubelet/pods/x/volumes/kubernetes.io~secret/tok",
            "/run/netns/cni-1",
            "/var/snap/lxd/common/ns",
            "/run/credentials/getty@tty1.service",
            "/run/user/1000/containers/storage/overlay/x",
            "/run/user/1000/doc",
        ] {
            assert!(!watch_memory_fs(p, "rw"), "{p}");
        }
        assert!(!watch_memory_fs("/srv/ro", "ro,nosuid"));
        assert!(is_memory_fs("tmpfs") && is_memory_fs("ramfs") && !is_memory_fs("ext4"));
    }

    #[test]
    fn sentinel_watches_every_host_tmpfs_once() {
        let t = "25 22 0:26 / /run rw,nosuid - tmpfs tmpfs rw,size=2681488k\n\
                 26 22 0:27 / /dev/shm rw,nosuid - tmpfs tmpfs rw\n\
                 27 25 0:28 / /run/lock rw - tmpfs tmpfs rw,size=5120k\n\
                 28 25 0:73 / /run/user/1000 rw - tmpfs tmpfs rw,mode=700\n\
                 29 25 0:50 / /run/credentials/a.service ro,nosuid - tmpfs tmpfs rw,size=1024k\n\
                 30 25 0:26 / /run/snapd/ns rw - tmpfs tmpfs rw\n\
                 31 22 0:187 / /tmp/build rw - tmpfs tmpfs rw,size=2097152k\n\
                 32 22 0:99 / /var/lib/docker/containers/abc/mounts/shm rw - tmpfs shm rw\n\
                 33 25 0:100 / /run/containerd/io.containerd.runtime.v2.task/k8s.io/x/rootfs rw - tmpfs tmpfs rw\n\
                 34 22 0:101 / /var/lib/kubelet/pods/p/volumes/kubernetes.io~projected/t rw - tmpfs tmpfs rw\n\
                 35 22 0:102 / /mnt/scratch rw - ramfs ramfs rw\n";
        let paths: Vec<String> = crate::sentinel::parse_mountinfo(t)
            .into_iter()
            .map(|m| m.path)
            .collect();
        // ramfs has no size to check: the storage report covers it.
        assert_eq!(
            paths,
            vec![
                "/run",
                "/dev/shm",
                "/run/lock",
                "/run/user/1000",
                "/tmp/build"
            ]
        );
        let m = crate::sentinel::Mount {
            path: "/run/user/1000".into(),
            fstype: "tmpfs".into(),
            device: "tmpfs".into(),
            dev_id: "0:73".into(),
        };
        assert_eq!(
            crate::sentinel::mount_name(&m),
            "/run/user/1000 (user runtime files, tmpfs in RAM)"
        );
    }

    #[test]
    fn mountinfo_rows_keep_options() {
        let t = "36 25 8:2 / /data rw,relatime shared:1 - xfs /dev/sdb1 rw,attr2,inode64,usrquota,prjquota\n\
                 37 25 0:50 / /run/credentials/x.service ro,nosuid - tmpfs tmpfs rw,size=1024k\n\
                 38 25 0:51 / /mnt/a\\040b rw - btrfs /dev/sdc rw,space_cache\n\
                 39 25 0:51 /sub /mnt/sub rw - btrfs /dev/sdc rw\n";
        let r = mount_rows(t);
        assert_eq!(r.len(), 4);
        assert!(r[0].super_opts.contains("usrquota"));
        assert_eq!(r[1].mount_opts, "ro,nosuid");
        assert_eq!(r[2].path, "/mnt/a b");
        let b = distinct(&r, &["btrfs"]);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].path, "/mnt/a b");
    }

    #[test]
    fn zpool_list_and_status() {
        let list = "tank\t1993421922304\t1794079730074\t199342192230\t90\tONLINE\nbackup\t999653638144\t10000000\t999643638144\t1\tDEGRADED\n";
        let mut pools = parse_zpool_list(list);
        assert_eq!(pools.len(), 2);
        assert_eq!(pools[0].cap_pct, 90.0);
        assert_eq!(pools[1].health, "DEGRADED");
        let status = "  pool: backup\n state: DEGRADED\nstatus: One or more devices could not be used because the label is missing or\n\tinvalid.  Sufficient replicas exist for the pool to continue\n\tfunctioning in a degraded state.\naction: Replace the device using 'zpool replace'.\n   see: http://zfsonlinux.org/msg/ZFS-8000-4J\n  scan: none requested\nconfig:\n\n\tNAME        STATE     READ WRITE CKSUM\n\tbackup      DEGRADED     0     0     0\n\t  mirror-0  DEGRADED     0     0     0\n\nerrors: No known data errors\n";
        let s = parse_zpool_status(status);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].0, "backup");
        assert!(
            s[0].1.starts_with("DEGRADED; One or more devices"),
            "{}",
            s[0].1
        );
        assert!(s[0].1.contains("degraded state."), "{}", s[0].1);
        assert!(parse_zpool_status("all pools are healthy\n").is_empty());
        pools[1].detail = s[0].1.clone();
        let r = Report {
            pools,
            ..Default::default()
        };
        let f = findings(&r, 85.0, 95.0, None);
        assert_eq!(
            (f[0].key.as_str(), f[0].level),
            ("zpool:tank", Level::Warning)
        );
        assert!(f[0].title.contains("90% full"));
        assert_eq!(
            (f[1].key.as_str(), f[1].level),
            ("zpool:backup", Level::Critical)
        );
        assert!(f[1].title.contains("is DEGRADED"), "{}", f[1].title);
    }

    #[test]
    fn btrfs_device_stats() {
        let t = "[/dev/sda2].write_io_errs    0\n[/dev/sda2].read_io_errs     0\n[/dev/sda2].flush_io_errs    0\n[/dev/sda2].corruption_errs  0\n[/dev/sda2].generation_errs  0\n[/dev/sdb2].write_io_errs    3\n[/dev/sdb2].read_io_errs     0\n[/dev/sdb2].flush_io_errs    0\n[/dev/sdb2].corruption_errs  12\n[/dev/sdb2].generation_errs  0\n";
        let e = parse_btrfs_stats("/srv", t);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].device, "/dev/sdb2");
        assert_eq!(
            e[0].counters,
            vec![("write_io_errs".into(), 3), ("corruption_errs".into(), 12)]
        );
        let f = findings(
            &Report {
                btrfs_errors: e,
                ..Default::default()
            },
            85.0,
            95.0,
            None,
        );
        assert_eq!(f[0].key, "btrfs:/dev/sdb2");
        assert_eq!(f[0].level, Level::Critical);
        assert!(f[0].title.contains("15 errors"));
    }

    #[test]
    fn storcli_and_ssacli() {
        let t = "CLI Version = 007.1017.0000.0000 May 10, 2019\nOperating system = Linux 5.4.0\nController = 0\nStatus = Success\nDescription = None\n\n\nVirtual Drives :\n==============\n\n---------------------------------------------------------------\nDG/VD TYPE  State Access Consist Cache Cac sCC     Size Name\n---------------------------------------------------------------\n0/0   RAID1 Optl  RW     Yes     RWBD  -   ON  1.089 TB os\n1/1   RAID5 Dgrd  RW     No      RWBD  -   ON  7.276 TB data\n---------------------------------------------------------------\n\nCac=CacheCade|Rec=Recovery|OfLn=OffLine|Pdgd=Partially Degraded|Dgrd=Degraded\n";
        let v = parse_storcli("storcli64", t);
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].name.as_str(), v[0].level), ("c0/v0", Some(Level::Ok)));
        assert_eq!(
            (v[1].name.as_str(), v[1].level),
            ("c0/v1", Some(Level::Critical))
        );
        assert!(v[1].state.contains("degraded"));
        let s = "\nSmart Array P440ar in Slot 0 (Embedded)   (sn: PDNLH0BRH7V2AB)\n\n   Array A (SAS, Unused Space: 0  MB)\n\n      logicaldrive 1 (558.88 GB, RAID 1, Interim Recovery Mode)\n\n      physicaldrive 1I:1:1 (port 1I:box 1:bay 1, SAS HDD, 600 GB, OK)\n      physicaldrive 1I:1:2 (port 1I:box 1:bay 2, SAS HDD, 600 GB, Failed)\n\n   Array B (SAS, Unused Space: 0  MB)\n\n      logicaldrive 2 (1.1 TB, RAID 1, OK)\n";
        let v = parse_ssacli("ssacli", s);
        assert_eq!(v.len(), 2);
        assert_eq!(
            (v[0].name.as_str(), v[0].level),
            ("slot0/ld1", Some(Level::Critical))
        );
        assert!(v[0].detail.contains("1I:1:2 Failed"), "{}", v[0].detail);
        assert_eq!(v[1].level, Some(Level::Ok));
        let f = findings(
            &Report {
                raid: v,
                ..Default::default()
            },
            85.0,
            95.0,
            None,
        );
        assert_eq!(f[0].key, "hwraid:ssacli:slot0/ld1");
    }

    #[test]
    fn repquota_with_and_without_raw_grace() {
        let raw = "*** Report for user quotas on device /dev/sda1\nBlock grace time: 7days; Inode grace time: 7days\n                        Block limits                File limits\nUser            used    soft    hard  grace    used  soft  hard  grace\n----------------------------------------------------------------------\nroot      --      20       0       0      0      2     0     0      0\nalice     +-  950000  900000 1000000 1767000000     10     0     0      0\nbob       --    1000 1000000 2000000      0    950   900  1000      0\n\n";
        let mount_of = |d: &str| {
            if d == "/dev/sda1" {
                "/home".to_string()
            } else {
                d.to_string()
            }
        };
        let q = parse_repquota(raw, &mount_of);
        assert_eq!(q.len(), 2);
        assert_eq!((q[0].fs.as_str(), q[0].name.as_str()), ("/home", "alice"));
        assert_eq!((q[0].used, q[0].hard), (950000 * 1024, 1000000 * 1024));
        assert!(q[0].over_soft());
        assert!((q[0].hard_pct().unwrap() - 95.0).abs() < 0.01);
        assert_eq!((q[1].files, q[1].files_hard), (950, 1000));
        assert!((q[1].hard_pct().unwrap() - 95.0).abs() < 0.01);
        let words = "*** Report for group quotas on device /dev/sdb1\nBlock grace time: 7days; Inode grace time: 7days\n                        Block limits                File limits\nGroup           used    soft    hard  grace    used  soft  hard  grace\n----------------------------------------------------------------------\nstaff     +-  1100000 1000000 1200000  6days     10     0     0\nusers     --    1000       0       0             5     0     0\n";
        let q = parse_repquota(words, &|d: &str| d.to_string());
        assert_eq!(q.len(), 1);
        assert_eq!(
            (q[0].kind.as_str(), q[0].name.as_str(), q[0].fs.as_str()),
            ("group", "staff", "/dev/sdb1")
        );
        assert_eq!(q[0].key(), "quota:/dev/sdb1:group:staff");
        let f = findings(
            &Report {
                quotas: q,
                ..Default::default()
            },
            85.0,
            95.0,
            Some(90.0),
        );
        assert_eq!(f[0].level, Level::Warning);
        assert!(f[0].body.contains("over the soft limit"));
        // Quota alerts off: nothing.
        assert!(findings(
            &Report {
                quotas: parse_repquota(raw, &mount_of),
                ..Default::default()
            },
            85.0,
            95.0,
            None
        )
        .is_empty());
    }

    #[test]
    fn xfs_quota_report() {
        let t = "User quota on /data (/dev/sdb1)\n                               Blocks                     \nUser ID          Used       Soft       Hard    Warn/Grace     \n---------- -------------------------------------------------- \nroot                0          0          0     00 [--------]\nalice         1048576     900000    1100000     00  [6 days]\n\nProject quota on /data (/dev/sdb1)\n                               Blocks                     \nProject ID       Used       Soft       Hard    Warn/Grace     \n---------- -------------------------------------------------- \n#0                  0          0          0     00 [--------]\nweb              1.9G         0         2G     00 [--------]\n\n";
        let q = parse_xfs_quota(t);
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].key(), "quota:/data:alice");
        assert_eq!(q[0].used, 1048576 * 1024);
        assert!(q[0].hard_pct().unwrap() > 95.0);
        assert_eq!((q[1].kind.as_str(), q[1].name.as_str()), ("project", "web"));
        assert!((q[1].hard_pct().unwrap() - 95.0).abs() < 0.1);
    }

    #[test]
    fn snapshots_btrfs_zfs_lvm() {
        let list = "ID 257 gen 1050 cgen 1049 top level 5 otime 2026-12-01 10:00:00 path .snapshots/1/snapshot\nID 258 gen 1100 cgen 1099 top level 5 otime 2026-12-20 03:00:01 path .snapshots/2/snapshot\n";
        let s = parse_btrfs_snapshots(list);
        assert_eq!(
            s[0],
            (
                257,
                ".snapshots/1/snapshot".into(),
                "2026-12-01 10:00:00".into()
            )
        );
        let q = "qgroupid         rfer         excl \n--------         ----         ---- \n0/5        5368709120     16384 \n0/257      4294967296  2147483648 \n0/258      4294967296     65536 \n";
        assert_eq!(
            parse_btrfs_qgroups(q),
            vec![(5, 16384), (257, 2 * GIB), (258, 65536)]
        );
        let z = parse_zfs_snapshots("tank/data@daily-2026-12-01\t5368709120\t1764547200\ntank/data@daily-2026-12-02\t1024\t1764633600\n");
        assert_eq!(z.len(), 2);
        assert_eq!((z[0].of.as_str(), z[0].bytes), ("tank/data", Some(5 * GIB)));
        let lvs = r#"  {
      "report": [
          {
              "lv": [
                  {"vg_name":"vg0", "lv_name":"pool", "lv_attr":"twi-aotz--", "lv_size":"107374182400", "data_percent":"91.50", "metadata_percent":"12.00", "origin":""},
                  {"vg_name":"vg0", "lv_name":"root", "lv_attr":"owi-aos---", "lv_size":"53687091200", "data_percent":"", "metadata_percent":"", "origin":""},
                  {"vg_name":"vg0", "lv_name":"root-snap", "lv_attr":"swi-a-s---", "lv_size":"10737418240", "data_percent":"25.00", "metadata_percent":"", "origin":"root"},
                  {"vg_name":"vg0", "lv_name":"thin1-snap", "lv_attr":"Vwi---tz-k", "lv_size":"10737418240", "data_percent":"40.00", "metadata_percent":"", "origin":"thin1"}
              ]
          }
      ]
  }"#;
        let (pools, snaps) = parse_lvs(lvs);
        assert_eq!(pools.len(), 1);
        assert_eq!((pools[0].data_pct, pools[0].meta_pct), (91.5, 12.0));
        assert_eq!(snaps.len(), 2);
        assert_eq!(
            (snaps[0].of.as_str(), snaps[0].bytes),
            ("vg0/root", Some(10 * GIB / 4))
        );
        assert_eq!(snaps[1].bytes, None);
        assert!(parse_lvs("not json").0.is_empty());
        let f = findings(
            &Report {
                thin_pools: pools,
                ..Default::default()
            },
            85.0,
            95.0,
            None,
        );
        assert_eq!(
            (f[0].key.as_str(), f[0].level),
            ("thinpool:vg0/pool", Level::Warning)
        );
        assert!(f[0].title.contains("data is 92% full"), "{}", f[0].title);
        // Snapshot lines for the filesystem each belongs to.
        let mut r = Report {
            snapshots: snaps,
            ..Default::default()
        };
        r.snapshots.extend(z);
        let root = MountRow {
            path: "/".into(),
            device: "/dev/mapper/vg0-root".into(),
            fstype: "ext4".into(),
            ..Default::default()
        };
        let l = gap_lines(&r, &root);
        assert!(l[0].starts_with("LVM snapshots"), "{l:?}");
        assert!(l.iter().any(|x| x.contains("vg0/root-snap")));
        let data = MountRow {
            path: "/data".into(),
            device: "tank/data".into(),
            fstype: "zfs".into(),
            ..Default::default()
        };
        let l = gap_lines(&r, &data);
        assert!(l[0].starts_with("ZFS snapshots: 2, 5"), "{l:?}");
    }

    #[test]
    fn collect_runs_only_what_applies_and_survives_missing_tools() {
        let rows = mount_rows(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 0:40 / /srv rw - btrfs /dev/sdb rw\n3 1 0:41 / /tank rw - zfs tank rw\n",
        );
        let mut calls: Vec<String> = Vec::new();
        let r = collect_with(
            &rows,
            Want::ALL,
            &mut |tool, args| {
                calls.push(format!("{tool} {}", args.join(" ")));
                match (tool, args.first().copied()) {
                    ("btrfs", Some("subvolume")) => Some(
                        "ID 300 gen 1 cgen 1 top level 5 otime 2026-12-01 00:00:00 path snaps/a\n"
                            .into(),
                    ),
                    ("btrfs", Some("qgroup")) => None,
                    ("zpool", Some("list")) => Some("tank\t100\t50\t50\t50\tONLINE\n".into()),
                    _ => None,
                }
            },
            &mut |p| {
                (p == "/").then_some(crate::sentinel::Usage {
                    total: 100 * GIB,
                    used: 50 * GIB,
                    avail: 45 * GIB,
                    ..Default::default()
                })
            },
        );
        assert_eq!(r.pools.len(), 1);
        assert_eq!(r.snapshots.len(), 1);
        assert_eq!(r.sizes_unknown, vec!["/srv".to_string()]);
        assert_eq!(r.reserved[0].bytes, 5 * GIB);
        assert!(r.reserved[0].lines()[0].starts_with("5% reserved for root on /: 5 GiB"));
        assert!(r.reserved[0].lines()[1].contains("tune2fs -m 1 /dev/sda1"));
        assert!(calls.iter().all(|c| !c.contains("xfs_quota")), "{calls:?}");
        let srv = rows[1].clone();
        assert!(gap_lines(&r, &srv)[0].contains("size unknown (btrfs quotas are off)"));
        // Nothing installed: an empty report, no panic.
        let none = collect_with(&rows, Want::ALL, &mut |_, _| None, &mut |_| None);
        assert_eq!(none, Report::default());
        let j = to_json(&r);
        assert_eq!(j["zfs_pools"][0]["name"], "tank");
        assert_eq!(j["reserved"][0]["bytes"], 5 * GIB);
    }

    #[test]
    fn install_hints_per_distribution() {
        assert_eq!(
            install_hint("ID=ubuntu\nID_LIKE=debian\n", "smartmontools"),
            "apt install smartmontools"
        );
        assert_eq!(
            install_hint("ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n", "x"),
            "dnf install x"
        );
        assert_eq!(
            install_hint("ID=opensuse-leap\nID_LIKE=\"suse opensuse\"\n", "x"),
            "zypper install x"
        );
        assert_eq!(install_hint("ID=alpine\n", "x"), "apk add x");
        assert_eq!(install_hint("", "x"), "install the x package");
    }

    #[test]
    fn config_defaults_and_overrides() {
        let none = |_: &str| None;
        assert_eq!(Config::from_raw(&none).unwrap(), Config::default());
        let get = |k: &str| match k {
            "DUX_QUOTA_ALERTS" => Some("false".to_string()),
            "DUX_QUOTA_PCT" => Some("80".to_string()),
            "DUX_STORAGE_EVERY" => Some("10m".to_string()),
            "DUX_REMOTE_TOP" => Some("no".to_string()),
            _ => None,
        };
        let c = Config::from_raw(&get).unwrap();
        assert!(!c.quota_alerts && !c.remote_top && c.probes);
        assert_eq!((c.quota_pct, c.every), (80.0, Duration::from_secs(600)));
        let bad = |k: &str| (k == "DUX_STORAGE_EVERY").then(|| "5s".to_string());
        assert!(Config::from_raw(&bad).is_err());
    }

    #[test]
    fn remote_top_names_the_biggest_folders() {
        let d = std::env::temp_dir().join(format!("dux-remote-{}", std::process::id()));
        std::fs::create_dir_all(d.join("big/inner")).unwrap();
        std::fs::create_dir_all(d.join("small")).unwrap();
        std::fs::write(d.join("big/inner/f"), vec![1u8; 400_000]).unwrap();
        std::fs::write(d.join("small/f"), vec![1u8; 10_000]).unwrap();
        let p = d.to_str().unwrap();
        let s = remote_top(p, Duration::from_secs(5));
        assert!(s.contains(&format!("Biggest in {p}: {p}/big ")), "{s}");
        assert!(s.contains("the biggest is inner"), "{s}");
        assert!(!s.contains("at least"), "{s}");
        // Out of budget at once: sizes are lower bounds.
        let t = top_sizes(p, Instant::now(), 10).unwrap();
        assert!(t.partial);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
