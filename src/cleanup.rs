//! `dux cleanup`: safe, levelled disk cleanup. Preview by default.
//!
//! Level 0  monitor only (nothing to do)
//! Level 1  shrink the systemd journal to a budget
//! Level 2  + rotated logs (oldest first, newest 3 kept), and big or fast
//!            active logs when the disk is at least 80% full
//! Level 3  + data that rebuilds itself: package caches, old temp files,
//!            old core dumps, the Docker build cache
//!
//! Safety rules applied to every action:
//! - nothing runs without `--apply`; the preview lists every action
//! - `/etc/dux/disable-actions` existing stops all actions
//! - symlinks are never followed and other filesystems are never entered
//! - files open by any process are never removed or truncated
//! - security and accounting logs are never touched
//! - commands run without a shell, with fixed arguments
//! - every applied action is appended to an audit log

use crate::util::CommandExt;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const KILL_SWITCH: &str = "/etc/dux/disable-actions";
pub const AUDIT_LOG: &str = "/var/log/dux/actions.log";

#[derive(Clone, Debug)]
pub struct Options {
    pub level: u8,
    /// Filesystem root the plan works under; "/" in production, a temp dir in tests.
    pub root: PathBuf,
    pub journal_max: u64,
    pub journal_max_age: String,
    pub big_log: u64,
    pub tail_keep: u64,
    pub rotated_keep: usize,
    /// Big active logs are only touched at or above this used %.
    pub logs_min_used_pct: f64,
    pub core_keep: usize,
    pub core_min_age_days: u64,
    /// Current used % of the filesystem holding /var/log.
    pub used_pct: f64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            level: 0,
            root: PathBuf::from("/"),
            journal_max: 1 << 30,
            journal_max_age: "30d".into(),
            big_log: 50 << 20,
            tail_keep: 10 << 20,
            rotated_keep: 3,
            logs_min_used_pct: 80.0,
            core_keep: 5,
            core_min_age_days: 14,
            used_pct: 0.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Run a fixed command (program and arguments, no shell).
    Run { program: String, args: Vec<String> },
    /// Remove one regular file that no process has open.
    Remove { path: PathBuf },
    /// Copy the last `keep` bytes to `<path>.dux-tail`, then truncate in place.
    TailAndTruncate { path: PathBuf, keep: u64 },
    /// Remove a build-output folder (`node_modules`, `target`...) and everything in it.
    RemoveTree { path: PathBuf },
    /// Remove an explicit selective list of single-link regular files (never
    /// a whole directory walk; never auto-eligible). Each entry carries the
    /// identity it had when planned; a file that no longer matches it is
    /// refused at the descriptor-relative unlink.
    RemoveFiles { paths: Vec<PlannedFile> },
    /// A file or folder the user picked by hand in the TUI's Disk usage
    /// and confirmed by typing (RISKY). Never planned by dux, never run by
    /// automatic cleanup. Applied only while it is still the entry that was
    /// picked (device and inode), and never to a system, never-listed,
    /// never-touch or mount-point path, through a symlink, or across a
    /// filesystem (`check_picked`).
    RemovePicked { path: PathBuf, dev: u64, ino: u64 },
    /// One duplicate the user picked in `dux dupes` (RISKY, never
    /// automatic): a copy of a file whose identical copy elsewhere stays,
    /// or an extra tag of a Docker image. `crate::dupes::verify` checks the
    /// copy that stays (read again) or the image's other tags at the moment
    /// of the action; `path` is the copy (for a tag, Docker's data root).
    RemoveDuplicate {
        path: PathBuf,
        dup: Box<crate::dupes::Removal>,
    },
    /// Log maintenance: compress a rotated log, write or remove a logrotate
    /// rule dux wrote (`logops`).
    Log(crate::logops::LogOp),
}

/// One file of a selective plan with the identity it was planned with.
/// Dereferences to its path so callers can treat it as one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedFile {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub mtime: i64,
    pub size: u64,
    /// The plan promised a single-link file: refuse when it has more now.
    pub single_link: bool,
}

impl std::ops::Deref for PlannedFile {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl PlannedFile {
    /// Is `st` (a no-follow stat of the name now) still the planned file?
    pub(crate) fn matches(&self, st: &libc::stat) -> Result<()> {
        crate::refuse_unless!(
            st.st_dev == self.dev
                && st.st_ino == self.ino
                && st.st_mtime == self.mtime
                && st.st_size as u64 == self.size,
            "{} is not the file that was planned (replaced or changed); skipped",
            self.path.display()
        );
        crate::refuse_unless!(
            !self.single_link || st.st_nlink == 1,
            "{} has {} hard links; skipped",
            self.path.display(),
            st.st_nlink
        );
        Ok(())
    }
}

/// Explicit rule origin of an `Item`. Automatic cleanup never infers approval
/// from action shape alone: provenance and action shape must both match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provenance {
    JournalVacuum,
    RotatedLog,
    LogTail,
    ProjectBuildOutput,
    DockerImages,
    DockerVolumes,
    /// Picked by hand in `dux dupes`; never automatic.
    Duplicates,
    /// A rotated log to compress (`compress`).
    CompressRotated,
    /// A logrotate rule dux writes or removes (`logrotate`).
    LogrotateRule,
    Unprovenanced,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub level: u8,
    pub what: String,
    pub action: Action,
    /// Estimated bytes freed.
    pub frees: u64,
    pub provenance: Provenance,
}

/// Logs that may be legally or forensically required, or are sparse files
/// whose apparent size is not real disk use.
/// Also database, mail and kernel logs (spec A7.3).
const PROTECTED: &[&str] = &[
    "auth.log",
    "secure",
    "wtmp",
    "btmp",
    "lastlog",
    "faillog",
    "audit",
    "mysql",
    "mariadb",
    "postgresql",
    "mongodb",
    "redis",
    "mail",
    "mail.log",
    "maillog",
    "kern.log",
    "kern",
    "dmesg",
];

/// Binary logs that are never truncated or deleted by path: journald's
/// database (shrink it with `journalctl --vacuum-*` only) and sysstat data.
pub fn is_binary_log(path: &Path) -> bool {
    let p = path.to_string_lossy();
    p.contains("/journal/")
        || p.ends_with(".journal")
        || p.ends_with(".journal~")
        || p.contains("/sysstat/")
}

pub fn is_protected(rel_to_log: &Path) -> bool {
    rel_to_log.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        PROTECTED
            .iter()
            .any(|p| s == *p || s.starts_with(&format!("{p}.")) || s.starts_with(&format!("{p}-")))
    })
}

/// File kinds that are data, not logs: a database, dump, archive or binary
/// must never be truncated even if it sits in a folder named `logs`.
pub fn is_data_file(name: &str) -> bool {
    const DATA: &[&str] = &[
        ".sqlite",
        ".sqlite3",
        ".sqlite-wal",
        ".sqlite-shm",
        ".db",
        ".db-wal",
        ".db-shm",
        ".mdb",
        ".sql",
        ".dump",
        ".bak",
        ".backup",
        ".old",
        ".tar",
        ".tgz",
        ".zip",
        ".7z",
        ".rar",
        ".iso",
        ".img",
        ".qcow2",
        ".bin",
        ".dat",
        ".csv",
        ".tsv",
        ".parquet",
        ".pid",
        ".sock",
        ".lock",
    ];
    let n = name.to_ascii_lowercase();
    // A compound archive (`backup.tar.xz`) is data even though `.xz` alone is
    // a normal logrotate compression suffix.
    n.contains(".tar.") || DATA.iter().any(|e| n.ends_with(e))
}

/// "syslog.2.gz" -> Some("syslog"); "app.log.1" -> Some("app.log");
/// "dpkg.log-20261120.gz" -> Some("dpkg.log"); "syslog" -> None.
pub fn rotated_base(name: &str) -> Option<String> {
    let mut n = name.to_string();
    for ext in [".gz", ".xz", ".zst", ".bz2"] {
        if let Some(s) = n.strip_suffix(ext) {
            n = s.to_string();
            break;
        }
    }
    let compressed = n.len() != name.len();
    if let Some(s) = n.strip_suffix(".old") {
        return Some(s.to_string());
    }
    if let Some((base, num)) = n.rsplit_once('.') {
        if !num.is_empty()
            && num.len() <= 3
            && num.chars().all(|c| c.is_ascii_digit())
            && !base.is_empty()
        {
            return Some(base.to_string());
        }
    }
    if let Some((base, date)) = n.rsplit_once('-') {
        if date.len() == 8 && date.chars().all(|c| c.is_ascii_digit()) && !base.is_empty() {
            return Some(base.to_string());
        }
    }
    // A plain compressed log ("foo.log.gz") is an archive too.
    compressed.then_some(n)
}

/// Every path any process currently has open (inode identity). `None` when
/// `/proc` cannot be scanned at all, so callers that delete can fail closed.
/// `strict`: any error other than a process or descriptor that went away
/// (ENOENT) also gives `None`, because an unreadable `/proc/<pid>/fd` could
/// hide the very file about to be removed.
fn scan_open_files(proc_root: &Path, strict: bool) -> Option<HashSet<(u64, u64)>> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let mut out = HashSet::new();
    let procs = std::fs::read_dir(proc_root).ok()?;
    for p in procs {
        let p = match p {
            Ok(p) => p,
            Err(_) if strict => return None,
            Err(_) => continue,
        };
        if !p
            .file_name()
            .to_string_lossy()
            .chars()
            .all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let fds = match std::fs::read_dir(p.path().join("fd")) {
            Ok(fds) => fds,
            Err(e) if gone(&e) || !strict => continue,
            Err(_) => return None,
        };
        for fd in fds {
            let fd = match fd {
                Ok(fd) => fd,
                Err(e) if gone(&e) || !strict => continue,
                Err(_) => return None,
            };
            match std::fs::metadata(fd.path()) {
                Ok(m) => {
                    if m.is_file() {
                        out.insert((m.dev(), m.ino()));
                    }
                }
                Err(e) if gone(&e) || !strict => {}
                Err(_) => return None,
            }
        }
    }
    Some(out)
}

/// The strict scan destructive paths use.
pub(crate) fn open_files() -> Option<HashSet<(u64, u64)>> {
    scan_open_files(Path::new("/proc"), true)
}

/// `files_under` for other modules.
pub fn files_under_pub(dir: &Path, max_depth: usize) -> Vec<(PathBuf, std::fs::Metadata)> {
    files_under(dir, max_depth)
}

pub fn dir_bytes_pub(dir: &Path) -> u64 {
    dir_bytes(dir)
}

/// Regular files under `dir` on the same filesystem, without following symlinks.
fn files_under(dir: &Path, max_depth: usize) -> Vec<(PathBuf, std::fs::Metadata)> {
    let mut out = Vec::new();
    let Ok(root) = std::fs::symlink_metadata(dir) else {
        return out;
    };
    let dev = root.dev();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.dev() != dev {
                continue;
            }
            if m.is_dir() && depth < max_depth {
                stack.push((e.path(), depth + 1));
            } else if m.is_file() {
                out.push((e.path(), m));
            }
        }
    }
    out
}

fn has_program(name: &str) -> bool {
    crate::util::which(name).is_some()
}

fn dir_bytes(dir: &Path) -> u64 {
    // A hard-linked file takes its space once, like du counts it.
    let mut seen = std::collections::HashSet::new();
    files_under(dir, 8)
        .iter()
        .filter(|(_, m)| m.nlink() < 2 || seen.insert((m.dev(), m.ino())))
        .map(|(_, m)| m.blocks() * 512)
        .sum()
}

/// logrotate config path covering `log`, if any (simple glob match on the
/// path lines of /etc/logrotate.conf and /etc/logrotate.d/*).
///
/// `logrotate -f CONFIG` rotates every log the config lists, so a config
/// that also lists a protected log (auth.log, secure, audit...) is never
/// returned: the caller then falls back to keeping the tail of this one log.
fn logrotate_config_for(root: &Path, log: &Path) -> Option<PathBuf> {
    // Regular files only: a symlink in logrotate.d must not redirect a
    // root-run `logrotate -f` to an attacker-controlled file.
    let regular = |p: &Path| {
        std::fs::symlink_metadata(p)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
    };
    let mut files = vec![root.join("etc/logrotate.conf")];
    if let Ok(rd) = std::fs::read_dir(root.join("etc/logrotate.d")) {
        files.extend(rd.flatten().map(|e| e.path()).filter(|p| regular(p)));
    }
    let target = Path::new("/").join(log.strip_prefix(root).unwrap_or(log));
    let target = target.to_string_lossy();
    for f in files {
        if !regular(&f) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        // `-f` runs prerotate/postrotate/… scripts as root, and `include`
        // pulls in files whose contents we cannot vet. Only pure rotation
        // configs are used; anything else falls back to truncation.
        if has_script(&text) {
            continue;
        }
        if f.ends_with("etc/logrotate.conf")
            && text.lines().any(|l| l.trim().starts_with("include"))
        {
            continue;
        }
        let patterns: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with('/'))
            .flat_map(|l| l.trim_end_matches('{').split_whitespace())
            .map(|p| p.trim_matches('"'))
            .collect();
        if patterns.iter().any(|p| glob_match(p, &target)) {
            // Forced only when every path the config lists is under
            // /var/log, not protected (any part of it) and not near a
            // never-touch path; otherwise the log is truncated on its own.
            // Patterns name real paths (/var/log/...), whatever `root` is.
            let safe = patterns.iter().all(|p| {
                let p = Path::new(p);
                // ".." could name a path outside /var/log once resolved.
                if p.components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return false;
                }
                let Ok(rel) = p.strip_prefix("/var/log") else {
                    return false;
                };
                let literal: PathBuf = p
                    .components()
                    .take_while(|c| !c.as_os_str().to_string_lossy().contains(['*', '?', '[']))
                    .collect();
                !is_protected(rel) && !crate::protect::is_protected(&literal)
            });
            return safe.then_some(f);
        }
    }
    None
}

/// Does a logrotate config contain a directive that runs a shell command?
fn has_script(text: &str) -> bool {
    text.lines().map(str::trim).any(|l| {
        matches!(
            l.split_whitespace().next().unwrap_or(""),
            "prerotate" | "postrotate" | "firstaction" | "lastaction" | "preremove"
        )
    })
}

/// `*` matches any run of characters except '/'; everything else is literal.
pub fn glob_match(pat: &str, s: &str) -> bool {
    fn rec(p: &[u8], s: &[u8]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(b'*') => (0..=s.len())
                .take_while(|&i| i == 0 || s[i - 1] != b'/')
                .any(|i| rec(&p[1..], &s[i..])),
            Some(&c) => s.first() == Some(&c) && rec(&p[1..], &s[1..]),
        }
    }
    rec(pat.as_bytes(), s.as_bytes())
}

pub fn journal_usage() -> Option<u64> {
    let out = crate::util::command("journalctl")
        .arg("--disk-usage")
        .capped_output(std::time::Duration::from_secs(30), 1 << 20)
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // "Archived and active journals take up 800.4M in the file system."
    let word = text.split_whitespace().find(|w| {
        w.ends_with(['K', 'M', 'G', 'T', 'B'])
            && w.chars().next().is_some_and(|c| c.is_ascii_digit())
    })?;
    crate::sentinel::parse_bytes(word.trim_end_matches('B')).ok()
}

/// Build the plan for a level. Nothing is changed.
pub fn plan(o: &Options) -> Vec<Item> {
    let mut items = Vec::new();
    if o.level == 0 {
        return items;
    }
    let open = open_now();

    // Level 1: journal.
    if o.root == Path::new("/") && has_program("journalctl") {
        if let Some(used) = journal_usage() {
            if used > o.journal_max {
                items.push(Item {
                    level: 1,
                    what: format!(
                        "systemd journal is {}, budget {}",
                        crate::util::human(used as i64),
                        crate::util::human(o.journal_max as i64)
                    ),
                    action: Action::Run {
                        program: "journalctl".into(),
                        args: vec![
                            format!("--vacuum-size={}", o.journal_max),
                            format!("--vacuum-time={}", o.journal_max_age),
                        ],
                    },
                    provenance: Provenance::JournalVacuum,
                    frees: used - o.journal_max,
                });
            }
        }
    }
    if o.level < 2 {
        return items;
    }

    items.extend(log_items(
        o,
        &o.root.join("var/log"),
        Some(&o.root.join("var/lib/docker/containers")),
        &open,
    ));
    if o.level < 3 {
        return items;
    }

    // Level 3: data that rebuilds itself.
    let prod = o.root == Path::new("/");
    let apt = o.root.join("var/cache/apt/archives");
    let apt_bytes = dir_bytes(&apt);
    if prod && apt_bytes >= 16 << 20 && has_program("apt-get") {
        items.push(Item {
            level: 3,
            what: "apt package cache".into(),
            action: Action::Run {
                program: "apt-get".into(),
                args: vec!["clean".into()],
            },
            provenance: Provenance::Unprovenanced,
            frees: apt_bytes,
        });
    }
    let dnf = o.root.join("var/cache/dnf");
    let dnf_bytes = dir_bytes(&dnf);
    if prod && dnf_bytes >= 16 << 20 && has_program("dnf") {
        items.push(Item {
            level: 3,
            what: "dnf package cache".into(),
            action: Action::Run {
                program: "dnf".into(),
                args: vec!["clean".into(), "packages".into()],
            },
            provenance: Provenance::Unprovenanced,
            frees: dnf_bytes,
        });
    }
    if prod && has_program("systemd-tmpfiles") {
        items.push(Item {
            level: 3,
            what: "old temporary files (systemd-tmpfiles age rules)".into(),
            action: Action::Run {
                program: "systemd-tmpfiles".into(),
                args: vec![
                    "--clean".into(),
                    "--prefix=/tmp".into(),
                    "--prefix=/var/tmp".into(),
                ],
            },
            provenance: Provenance::Unprovenanced,
            frees: 0,
        });
    }
    let now = crate::util::now_secs();
    for d in ["var/crash", "var/lib/systemd/coredump"] {
        let mut dumps: Vec<(PathBuf, std::fs::Metadata)> = files_under(&o.root.join(d), 1)
            .into_iter()
            .filter(|(_, m)| !open.contains(&(m.dev(), m.ino())))
            .collect();
        dumps.sort_by_key(|(_, m)| std::cmp::Reverse(m.mtime()));
        for (p, m) in dumps.into_iter().skip(o.core_keep) {
            // A future mtime (clock skew, restored backup) is age 0, not "very old".
            let age = u64::try_from(now - m.mtime()).unwrap_or(0);
            if age >= o.core_min_age_days * 86_400 {
                items.push(Item {
                    level: 3,
                    what: "old crash or core dump".into(),
                    action: Action::Remove { path: p },
                    provenance: Provenance::Unprovenanced,
                    frees: m.blocks() * 512,
                });
            }
        }
    }
    if prod && has_program("docker") {
        items.push(Item {
            level: 3,
            what: "Docker build cache older than 7 days".into(),
            action: Action::Run {
                program: "docker".into(),
                args: vec![
                    "builder".into(),
                    "prune".into(),
                    "-f".into(),
                    "--filter".into(),
                    "until=168h".into(),
                ],
            },
            provenance: Provenance::Unprovenanced,
            frees: 0,
        });
    }
    items
}

#[cfg(test)]
thread_local! {
    /// Per-test audit log and kill switch, so tests never write to or
    /// depend on the host's files.
    static TEST_AUDIT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static TEST_KILL: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_audit_log(p: Option<PathBuf>) {
    TEST_AUDIT.with(|t| *t.borrow_mut() = p);
}

#[cfg(test)]
pub(crate) fn set_test_kill_switch(p: Option<PathBuf>) {
    TEST_KILL.with(|t| *t.borrow_mut() = p);
}

/// Where audit records go: AUDIT_LOG, or a temp file under `cargo test`.
pub(crate) fn audit_log_path() -> PathBuf {
    #[cfg(test)]
    {
        TEST_AUDIT.with(|t| t.borrow().clone()).unwrap_or_else(|| {
            std::env::temp_dir().join(format!("dux-test-audit-{}.log", std::process::id()))
        })
    }
    #[cfg(not(test))]
    {
        PathBuf::from(AUDIT_LOG)
    }
}

/// Is the kill switch (SAFE-9) in place?
pub(crate) fn kill_switch_active() -> bool {
    #[cfg(test)]
    let p = TEST_KILL
        .with(|t| t.borrow().clone())
        .unwrap_or_else(|| std::env::temp_dir().join("dux-test-no-kill-switch"));
    #[cfg(not(test))]
    let p = PathBuf::from(KILL_SWITCH);
    p.exists()
}

/// Append one record to the audit log (SAFE-8). Errors when it cannot be
/// written, so a change that cannot be recorded is not made.
pub fn try_audit(entry: serde_json::Value) -> Result<()> {
    use std::io::Write;
    let path = audit_log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("cannot open the audit log {}", path.display()))?;
    // One write_all of a single buffer: `write_fmt` issues multiple small
    // write() calls that can interleave between concurrent processes on an
    // O_APPEND file. With O_APPEND a single write(2) is atomic.
    let line = format!("{entry}\n").into_bytes();
    f.write_all(&line)
        .with_context(|| format!("cannot write the audit log {}", path.display()))
}

/// Best-effort audit for summary records written after the checked ones
/// (the per-action records come from `apply`, which refuses without them).
pub fn audit(entry: serde_json::Value) {
    let _ = try_audit(entry);
}

/// The never-touch check for one action, on every path it writes. Fails
/// closed when the list cannot be read.
/// Rotated copies to remove and big active logs to truncate under `log_dir`
/// (and container logs in `docker`): the level-2 rules, for /var/log or any
/// folder approved for automatic cleanup.
pub fn log_items(
    o: &Options,
    log_dir: &Path,
    docker: Option<&Path>,
    open: &HashSet<(u64, u64)>,
) -> Vec<Item> {
    let mut items = Vec::new();
    // Everything under /var/log is a log; elsewhere only files that look
    // like one (a big database file or backup.tar.1 is never touched).
    let all_logs = log_dir == o.root.join("var/log");
    // Level 2a: rotated logs, newest `rotated_keep` of each kept.
    let mut groups: HashMap<(PathBuf, String), Vec<(PathBuf, std::fs::Metadata)>> = HashMap::new();
    for (p, m) in files_under(log_dir, 6) {
        let rel = p.strip_prefix(log_dir).unwrap_or(&p).to_path_buf();
        let name = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if is_protected(&rel)
            || is_binary_log(&p)
            || is_data_file(&name)
            || open.contains(&(m.dev(), m.ino()))
        {
            continue;
        }
        if !all_logs && !looks_like_log(&p) {
            continue;
        }
        if let Some(base) = rotated_base(&name) {
            groups
                .entry((p.parent().unwrap_or(log_dir).to_path_buf(), base))
                .or_default()
                .push((p, m));
        }
    }
    let mut rotated: Vec<Item> = Vec::new();
    for ((_, base), mut files) in groups {
        files.sort_by_key(|(_, m)| std::cmp::Reverse(m.mtime()));
        for (p, m) in files.into_iter().skip(o.rotated_keep) {
            rotated.push(Item {
                level: 2,
                what: format!("rotated log of {base}"),
                action: Action::Remove { path: p },
                provenance: Provenance::RotatedLog,
                frees: m.blocks() * 512,
            });
        }
    }
    rotated.sort_by_key(|i| std::cmp::Reverse(i.frees));
    items.extend(rotated);

    // Level 2b: big active logs, only when the disk is getting full.
    if o.used_pct >= o.logs_min_used_pct {
        let mut candidates: Vec<(PathBuf, std::fs::Metadata, bool)> = files_under(log_dir, 6)
            .into_iter()
            .filter(|(p, _)| {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                rotated_base(&name).is_none()
                    && !is_protected(p.strip_prefix(log_dir).unwrap_or(p))
                    && !is_binary_log(p)
                    && !is_data_file(&name)
                    && (all_logs || looks_like_log(p))
            })
            .map(|(p, m)| (p, m, false))
            .collect();
        if let Some(docker) = docker {
            candidates.extend(
                files_under(docker, 1)
                    .into_iter()
                    .filter(|(p, _)| p.to_string_lossy().ends_with("-json.log"))
                    .map(|(p, m)| (p, m, true)),
            );
        }
        let mut forced: HashSet<PathBuf> = HashSet::new();
        for (p, m, is_docker) in candidates {
            let bytes = m.blocks() * 512;
            if bytes < o.big_log {
                continue;
            }
            let conf = (!is_docker)
                .then(|| logrotate_config_for(&o.root, &p))
                .flatten();
            // One forced rotation per config, however many of its logs are big.
            if let Some(c) = &conf {
                if !forced.insert(c.clone()) {
                    continue;
                }
            }
            let item = match conf {
                Some(c) => Item {
                    level: 2,
                    what: format!(
                        "big log {} ({}), rotate with its logrotate config",
                        p.display(),
                        crate::util::human(bytes as i64)
                    ),
                    action: Action::Run {
                        program: "logrotate".into(),
                        args: vec!["-f".into(), c.to_string_lossy().into_owned()],
                    },
                    provenance: Provenance::Unprovenanced,
                    frees: bytes.saturating_sub(o.tail_keep),
                },
                None => Item {
                    level: 2,
                    what: format!(
                        "big {} {} ({}), keep last {} then truncate",
                        if is_docker { "container log" } else { "log" },
                        p.display(),
                        crate::util::human(bytes as i64),
                        crate::util::human(o.tail_keep as i64)
                    ),
                    action: Action::TailAndTruncate {
                        path: p,
                        keep: o.tail_keep,
                    },
                    provenance: Provenance::LogTail,
                    frees: bytes.saturating_sub(o.tail_keep),
                },
            };
            items.push(item);
        }
    }
    items
}

fn looks_like_log(p: &Path) -> bool {
    let dir = p.parent().unwrap_or(Path::new("")).to_string_lossy();
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    if is_data_file(&name) {
        return false;
    }
    crate::insight::is_log(dir.as_bytes(), name.as_bytes())
}

/// Files some process has open (dev, inode). Empty if `/proc` is unreadable
/// (read-only callers only; destructive paths check `open_files` directly).
pub fn open_now() -> HashSet<(u64, u64)> {
    scan_open_files(Path::new("/proc"), false).unwrap_or_default()
}

/// The paths an action changes, for never-touch and approved-folder checks.
pub fn targets(item: &Item) -> Option<Vec<PathBuf>> {
    Some(match &item.action {
        Action::Remove { path }
        | Action::RemoveTree { path }
        | Action::RemovePicked { path, .. }
        | Action::RemoveDuplicate { path, .. } => {
            vec![path.clone()]
        }
        Action::RemoveFiles { paths } => paths.iter().map(|f| f.path.clone()).collect(),
        Action::TailAndTruncate { path, .. } => vec![path.clone(), tail_path(path)],
        Action::Run { program, args } => crate::protect::command_scope(program, args)?,
        Action::Log(op) => op.targets(),
    })
}

pub fn allowed(item: &Item) -> Result<()> {
    let targets: Vec<PathBuf> = match &item.action {
        Action::Remove { path }
        | Action::RemoveTree { path }
        | Action::RemovePicked { path, .. }
        | Action::RemoveDuplicate { path, .. } => {
            vec![path.clone()]
        }
        Action::RemoveFiles { paths } => paths.iter().map(|f| f.path.clone()).collect(),
        Action::TailAndTruncate { path, .. } => vec![path.clone(), tail_path(path)],
        Action::Log(op) => op.targets(),
        Action::Run { program, args } => match crate::protect::command_scope(program, args) {
            Some(dirs) => dirs,
            None => {
                // A command whose reach dux does not know may only run when
                // nothing is protected.
                crate::refuse_unless!(
                    crate::protect::policy_from(Path::new(crate::protect::FILE))?.is_empty(),
                    "{program} has no known scope and a never-touch list is in effect; skipped"
                );
                Vec::new()
            }
        },
    };
    for p in &targets {
        // The quarantine is never a cleanup target: only `dux undo --purge`
        // deletes from it.
        crate::refuse_unless!(
            !crate::quarantine::inside(p),
            "{} is in the dux quarantine; use dux undo --purge",
            p.display()
        );
        crate::protect::check(p)?;
    }
    Ok(())
}

/// Dry run of one action (`dux fix --dry-run`): every check `apply` makes,
/// nothing changed. A command with a dry-run mode of its own is run in it
/// (go clean -n); others are checked to exist. Returns what would happen.
pub fn check(item: &Item) -> Result<String> {
    allowed(item)?;
    crate::refuse_unless!(!kill_switch_active(), "actions disabled by {KILL_SWITCH}");
    crate::gitbloat::precheck(&item.action)?;
    match &item.action {
        Action::Run { program, args } => {
            // runuser -u USER -- env VAR=... TOOL ARGS: the tool is the first
            // word after env that is not an assignment.
            let tool = if program == "runuser" {
                args.iter()
                    .skip_while(|a| *a != "env")
                    .skip(1)
                    .find(|a| !a.contains('='))
                    .cloned()
                    .unwrap_or_default()
            } else {
                program.clone()
            };
            let name = Path::new(&tool)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            anyhow::ensure!(
                Path::new(&tool).is_absolute() && Path::new(&tool).is_file() || has_program(&tool),
                "{tool} is not installed here"
            );
            // go clean has a real dry run: -n prints what it would remove.
            if name == "go" && args.iter().any(|a| a == "clean") {
                let mut a = args.clone();
                let pos = a.iter().position(|x| x == "clean").unwrap_or(0);
                a.insert(pos + 1, "-n".into());
                let out = crate::util::command(program)
                    .args(&a)
                    .capped_output(std::time::Duration::from_secs(60), 8 << 20)?;
                anyhow::ensure!(
                    out.status.success(),
                    "go clean -n failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                let first = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                return Ok(format!("go clean -n: {first}"));
            }
            Ok(format!("would run: {program} {}", args.join(" ")))
        }
        Action::Remove { path } => {
            let blocks = check_regular_file_not_open(path, None)?;
            Ok(format!(
                "would remove {} ({})",
                path.display(),
                crate::util::human((blocks * 512) as i64)
            ))
        }
        Action::RemoveFiles { paths } => {
            anyhow::ensure!(!paths.is_empty(), "no files selected");
            let mut total = 0u64;
            for f in paths {
                total = total.saturating_add(check_regular_file_not_open(&f.path, Some(f))?);
            }
            Ok(format!(
                "would remove {} selected files ({})",
                paths.len(),
                crate::util::human((total.saturating_mul(512)) as i64)
            ))
        }
        Action::TailAndTruncate { path, keep } => {
            crate::refuse_unless!(!is_binary_log(path), "{} is a binary log", path.display());
            let (parent, name) = split_parent(path)?;
            let dir = open_dir_nofollow(&parent)?;
            let st = fstatat_nofollow(&dir, &name)?;
            anyhow::ensure!(
                st.st_mode & libc::S_IFMT == libc::S_IFREG,
                "{} is not a regular file",
                path.display()
            );
            crate::refuse_unless!(
                st.st_nlink == 1,
                "{} has {} hard links",
                path.display(),
                st.st_nlink
            );
            Ok(format!(
                "would empty {} in place ({} now, last {} kept aside)",
                path.display(),
                crate::util::human(st.st_size),
                crate::util::human(*keep as i64)
            ))
        }
        Action::RemoveTree { path } => {
            remove_tree_opts(path, true)?;
            Ok(format!(
                "would remove folder {} ({})",
                path.display(),
                crate::util::human(dir_bytes(path) as i64)
            ))
        }
        Action::RemoveDuplicate { path, dup } => {
            crate::dupes::verify(path, dup)?;
            match &**dup {
                crate::dupes::Removal::File { file, .. } => {
                    check_regular_file_not_open(path, Some(file))?;
                    Ok(format!("would remove duplicate {}", path.display()))
                }
                crate::dupes::Removal::Tag { tag, .. } => Ok(format!("would untag {tag}")),
            }
        }
        Action::Log(op) => op.check(),
        Action::RemovePicked { path, dev, ino } => {
            let dir = check_picked(path, *dev, *ino)?;
            Ok(format!(
                "would remove {} {}",
                if dir { "folder" } else { "file" },
                path.display()
            ))
        }
    }
}

/// Every check a hand-picked delete (`Action::RemovePicked`) makes, at
/// planning and again at the moment of the action (SAFE-3..6): an absolute
/// path that is its own real location (no symlink on the way), not a
/// system or top-level path, not never-listed (databases, swap, app state),
/// not on, in or holding a never-touch path, still the entry picked
/// (device and inode, so still on the scanned filesystem), a regular file
/// or a real folder, and with no filesystem mounted at or inside it.
/// Returns whether it is a folder.
pub fn check_picked(path: &Path, dev: u64, ino: u64) -> Result<bool> {
    anyhow::ensure!(
        path.is_absolute(),
        "{} is not an absolute path",
        path.display()
    );
    let real = real_location(path)?;
    let lexical = std::path::absolute(path)?;
    crate::refuse_unless!(
        real == lexical,
        "{} is reached through a symlink ({}); not deleted",
        path.display(),
        real.display()
    );
    let p = lexical.to_string_lossy().into_owned();
    crate::refuse_unless!(
        !system_path(&p),
        "{p} is a system or top-level path; dux will not delete it"
    );
    crate::refuse_unless!(
        !crate::quarantine::inside(&lexical),
        "{p} is in the dux quarantine; use dux undo --purge"
    );
    crate::refuse_unless!(
        !crate::catalog::never(&p),
        "{p} is never deleted by dux (database, swap, container or app state)"
    );
    crate::protect::check(&lexical)?;
    let m = std::fs::symlink_metadata(&lexical).with_context(|| p.clone())?;
    crate::refuse_unless!(
        m.dev() == dev && m.ino() == ino,
        "{p} is not the entry that was picked (replaced, moved or on another filesystem); not deleted"
    );
    crate::refuse_unless!(
        m.is_dir() || m.file_type().is_file(),
        "{p} is not a regular file or a real folder; not deleted"
    );
    crate::refuse_unless!(
        !has_mount_inside(&p)?,
        "{p} is a mount point or has a filesystem mounted inside it; not deleted"
    );
    Ok(m.is_dir())
}

/// The first file under `dir` (same filesystem, no symlinks followed) that
/// a process has open, if any. Errors when /proc cannot be scanned.
pub(crate) fn open_file_under(dir: &Path) -> Result<Option<PathBuf>> {
    let open = open_files().ok_or_else(|| {
        anyhow::Error::new(crate::util::Refused(format!(
            "cannot scan /proc for open files; {} not deleted",
            dir.display()
        )))
    })?;
    if open.is_empty() {
        return Ok(None);
    }
    Ok(files_under(dir, 4096)
        .into_iter()
        .find(|(_, m)| open.contains(&(m.dev(), m.ino())))
        .map(|(p, _)| p))
}

/// Apply a hand-picked delete: every `check_picked` check again, then a
/// file through its parent's handle (identity re-checked, not open), or a
/// folder tree that holds no open file, never leaving its filesystem.
fn remove_picked(path: &Path, dev: u64, ino: u64) -> Result<()> {
    if check_picked(path, dev, ino)? {
        if let Some(f) = open_file_under(path)? {
            crate::refuse_unless!(
                false,
                "{} is open in a process; {} not deleted",
                f.display(),
                path.display()
            );
        }
        remove_dir_same_fs(path).with_context(|| format!("removing {}", path.display()))
    } else {
        let m = std::fs::symlink_metadata(path)?;
        let f = PlannedFile {
            path: path.to_path_buf(),
            dev,
            ino,
            mtime: m.mtime(),
            size: m.len(),
            single_link: false,
        };
        remove_file_beneath_checked(path, Some(&f))
    }
}

fn check_regular_file_not_open(path: &Path, expect: Option<&PlannedFile>) -> Result<u64> {
    let (parent, name) = split_parent(path)?;
    let dir = open_dir_nofollow(&parent)?;
    let st = fstatat_nofollow(&dir, &name).with_context(|| format!("{}", path.display()))?;
    anyhow::ensure!(
        st.st_mode & libc::S_IFMT == libc::S_IFREG,
        "{} is not a regular file",
        path.display()
    );
    if let Some(f) = expect {
        f.matches(&st)?;
    }
    // If /proc cannot be scanned, refuse rather than risk a file
    // that is open somewhere.
    let open = open_files();
    crate::refuse_unless!(
        open.as_ref()
            .is_some_and(|s| !s.contains(&(st.st_dev, st.st_ino))),
        "{} may be open (cannot scan /proc); skipped",
        path.display()
    );
    Ok(st.st_blocks as u64)
}

pub(crate) fn action_audit_label(a: &Action) -> String {
    match a {
        Action::RemoveFiles { paths } => format!("remove_files({} files)", paths.len()),
        Action::RemoveDuplicate { path, dup } => match &**dup {
            crate::dupes::Removal::File { keep, .. } => format!(
                "remove_duplicate({}, kept {})",
                path.display(),
                keep.display()
            ),
            crate::dupes::Removal::Tag { runtime, tag, .. } => {
                format!("untag({runtime} {tag})")
            }
        },
        Action::Log(op) => op.label(),
        other => format!("{other:?}"),
    }
}

/// Apply one action. Re-checks safety at run time, not only when planning.
///
/// Audit (SAFE-8): an intent record is written before anything changes and
/// the action is refused when it cannot be; a result record with the
/// completed, failed and skipped counts follows every attempt, including a
/// selective batch stopped part way. A result record that cannot be written
/// is returned as an error.
pub fn apply(item: &Item) -> Result<()> {
    allowed(item)?;
    crate::refuse_unless!(!kill_switch_active(), "actions disabled by {KILL_SWITCH}");
    // A `git gc` re-checks rebase/merge state and git locks at run time.
    crate::gitbloat::precheck(&item.action)?;
    let label = action_audit_label(&item.action);
    let planned: u64 = match &item.action {
        Action::RemoveFiles { paths } => paths.len() as u64,
        _ => 1,
    };
    let t = crate::util::now_secs();
    try_audit(serde_json::json!({
        "t": t,
        "phase": "intent",
        "level": item.level,
        "what": item.what,
        "action": label,
        "frees": item.frees,
        "planned": planned,
    }))
    .map_err(|e| {
        anyhow::Error::new(crate::util::Refused(format!(
            "{e:#}; nothing was changed because the change could not be recorded"
        )))
    })?;
    let (mut completed, mut failed) = (0u64, 0u64);
    let result = match &item.action {
        Action::RemoveFiles { paths } => {
            let mut r = Ok(());
            for f in paths {
                if kill_switch_active() {
                    r = Err(anyhow::Error::new(crate::util::Refused(format!(
                        "actions disabled by {KILL_SWITCH} during selective batch"
                    ))));
                    break;
                }
                match remove_file_beneath_checked(&f.path, Some(f)) {
                    Ok(()) => completed += 1,
                    Err(e) => {
                        failed += 1;
                        r = Err(e);
                        break;
                    }
                }
            }
            r
        }
        single => {
            let r = apply_single(single);
            if r.is_ok() {
                completed = 1;
            } else {
                failed = 1;
            }
            r
        }
    };
    let recorded = try_audit(serde_json::json!({
        "t": crate::util::now_secs(),
        "phase": "result",
        "level": item.level,
        "what": item.what,
        "action": label,
        "frees": item.frees,
        "ok": result.is_ok(),
        "completed": completed,
        "failed": failed,
        "skipped": planned.saturating_sub(completed + failed),
        "error": result.as_ref().err().map(|e| format!("{e:#}")),
    }));
    match (result, recorded) {
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(a)) => Err(e.context(format!("{a:#}"))),
        (Ok(()), Err(a)) => {
            Err(a.context("the change was made but its audit record could not be written"))
        }
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// Every action except the selective batch, which `apply` counts per file.
fn apply_single(action: &Action) -> Result<()> {
    match action {
        Action::Run { program, args } => {
            let out = crate::util::command(program)
                .args(args)
                .capped_output(std::time::Duration::from_secs(600), 8 << 20)
                .with_context(|| format!("running {program}"))?;
            anyhow::ensure!(!out.timed_out, "{program} timed out after 10 minutes");
            anyhow::ensure!(
                out.status.success(),
                "{program} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            Ok(())
        }
        Action::Remove { path } => remove_file_beneath(path),
        Action::RemoveFiles { paths } => {
            for f in paths {
                remove_file_beneath_checked(&f.path, Some(f))?;
            }
            Ok(())
        }
        Action::TailAndTruncate { path, keep } => {
            crate::refuse_unless!(
                !is_binary_log(path),
                "{} is a binary log; use journalctl --vacuum-* instead",
                path.display()
            );
            tail_and_truncate(path, *keep)
        }
        Action::RemoveTree { path } => remove_tree(path),
        Action::RemovePicked { path, dev, ino } => remove_picked(path, *dev, *ino),
        Action::RemoveDuplicate { path, dup } => {
            // Checked again here, at the moment of the action: the copy
            // that stays still holds the same content (SAFE-5).
            crate::dupes::verify(path, dup)?;
            match &**dup {
                crate::dupes::Removal::File { file, .. } => {
                    remove_file_beneath_checked(path, Some(file))
                }
                crate::dupes::Removal::Tag { .. } => crate::dupes::untag(dup),
            }
        }
        Action::Log(op) => op.apply(),
    }
}

/// Paths a user may never delete from the browser: the system and the
/// top-level folders themselves.
pub fn system_path(p: &str) -> bool {
    const UNDER: &[&str] = &[
        "/proc",
        "/sys",
        "/dev",
        "/boot",
        "/etc",
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib32",
        "/lib64",
        "/run",
        "/snap",
        "/var/lib/dpkg",
        "/var/lib/apt",
        "/var/lib/rpm",
        "/var/lib/systemd",
        // Container runtimes and databases: clean these with their own tools.
        "/var/lib/docker",
        "/var/lib/containerd",
        "/var/lib/containers",
        "/var/lib/kubelet",
        "/var/lib/etcd",
        "/var/lib/mysql",
        "/var/lib/postgresql",
        "/var/lib/mongodb",
        "/var/lib/redis",
        "/var/lib/clickhouse",
        "/var/lib/elasticsearch",
    ];
    let p = p.trim_end_matches('/');
    p.is_empty()
        || p.matches('/').count() <= 1
        || p == "/var/lib"
        || p == "/var/log"
        || p == "/home"
        || UNDER
            .iter()
            .any(|u| p == *u || p.starts_with(&format!("{u}/")))
}

/// The real path of `path`: its parent canonicalized, plus the final name.
pub(crate) fn real_location(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .with_context(|| format!("{} has no final name", path.display()))?;
    anyhow::ensure!(
        name != ".." && name != ".",
        "{} must name an entry, not . or ..",
        path.display()
    );
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("/"),
    };
    let dir =
        std::fs::canonicalize(parent).with_context(|| format!("resolving {}", parent.display()))?;
    Ok(dir.join(name))
}

/// Is a filesystem mounted at or under `p`? Errors when the mount table
/// cannot be read: without it, dux cannot know, so it must not delete.
fn has_mount_inside(p: &str) -> Result<bool> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")
        .context("cannot read /proc/self/mountinfo; refusing a recursive delete")?;
    Ok(mounts
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .map(crate::sentinel::unescape_mount)
        .any(|mp| mp == p || mp.starts_with(&format!("{p}/"))))
}

/// Where tail_and_truncate keeps the end of a log.
fn tail_path(log: &Path) -> PathBuf {
    let mut s = log.as_os_str().to_owned();
    s.push(".dux-tail");
    PathBuf::from(s)
}

/// Remove a build-output folder. Refuses anything that is not a real folder
/// with a known build-output name, or that has a filesystem mounted inside it
/// (removing it would delete files on the other filesystem).
pub fn remove_tree(path: &Path) -> Result<()> {
    remove_tree_opts(path, false)
}

/// `dry`: every check, then stop before deleting.
pub(crate) fn remove_tree_opts(path: &Path, dry: bool) -> Result<()> {
    let m = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        m.is_dir() && !m.file_type().is_symlink(),
        "{} is not a real folder",
        path.display()
    );
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let parent = path.parent().unwrap_or(Path::new("/"));
    anyhow::ensure!(
        crate::insight::ARTIFACTS.contains(&name.as_ref())
            || crate::insight::conditional_artifact(
                &name,
                crate::insight::markers_on_disk(parent),
                &parent.to_string_lossy()
            )
            || crate::catalog::known_dir(path),
        "{} is not a known build-output folder",
        path.display()
    );
    // The path must be its own real location: a folder on the way swapped
    // for a symlink would point the checks below at the wrong place. The
    // delete then walks the same path with O_NOFOLLOW, so a swap after this
    // check fails instead of following the link.
    let real = real_location(path)?;
    let lexical = std::path::absolute(path)?;
    crate::refuse_unless!(
        real == lexical,
        "{} is reached through a symlink ({}); skipped",
        path.display(),
        real.display()
    );
    let p = lexical.to_string_lossy().into_owned();
    crate::refuse_unless!(
        !system_path(&p),
        "{p} is a system or top-level path; dux will not delete it"
    );
    crate::refuse_unless!(
        !has_mount_inside(&p)?,
        "{} has a filesystem mounted inside it",
        path.display()
    );
    if dry {
        // The same no-follow walk would be used: check it opens.
        open_dir_nofollow(&lexical)?;
        return Ok(());
    }
    remove_dir_same_fs(&lexical).with_context(|| format!("removing {p}"))
}

/// Delete a folder tree without ever leaving its filesystem or following a
/// symlink: every step goes through directory handles (openat/unlinkat with
/// O_NOFOLLOW), so a folder swapped for a symlink, or a filesystem mounted
/// inside while the delete runs, stops the delete instead of reaching
/// another disk. Stops at the first such entry and reports it.
pub fn remove_dir_same_fs(path: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("/"),
    };
    let name = path.file_name().context("no folder name")?;
    // The parent is reached without following any symlink on the way.
    let pfd = std::os::fd::IntoRawFd::into_raw_fd(open_dir_nofollow(parent)?);
    anyhow::ensure!(
        pfd >= 0,
        "opening {}: {}",
        parent.display(),
        std::io::Error::last_os_error()
    );
    let cname = CString::new(name.as_bytes())?;
    // The mount the tree starts on, taken from the folder itself.
    // SAFETY: pfd is open; cname is valid.
    let fd = unsafe {
        libc::openat(
            pfd,
            cname.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        // SAFETY: closing our own fd.
        unsafe { libc::close(pfd) };
        anyhow::bail!("{} is not a real folder: {e}", path.display());
    }
    let mount = mount_of(fd);
    // SAFETY: closing our own fd.
    unsafe { libc::close(fd) };
    let Some(mount) = mount else {
        // SAFETY: closing our own fd.
        unsafe { libc::close(pfd) };
        anyhow::bail!("cannot identify the filesystem of {}", path.display());
    };
    let r = rm_at(pfd, &cname, mount, path, 0);
    // SAFETY: closing our own fd.
    unsafe { libc::close(pfd) };
    r
}

/// Which mount an open directory is on: (device, mount id). The mount id
/// (statx STATX_MNT_ID) also tells apart a bind mount from the same disk;
/// kernels without it give 0 and only the device is compared.
fn mount_of(fd: libc::c_int) -> Option<(u64, u64)> {
    crate::util::fd_mount(fd)
}

fn rm_at(
    parent: libc::c_int,
    name: &std::ffi::CStr,
    mount: (u64, u64),
    shown: &Path,
    depth: usize,
) -> Result<()> {
    anyhow::ensure!(
        depth < 4096,
        "{} is nested too deeply to delete safely",
        shown.display()
    );
    // SAFETY: parent is an open directory fd; name is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            // Not a directory (a file, or a symlink, which is removed as a link).
            Some(libc::ENOTDIR) | Some(libc::ELOOP) => {
                // SAFETY: unlinking a name inside our open parent.
                let rc = unsafe { libc::unlinkat(parent, name.as_ptr(), 0) };
                anyhow::ensure!(
                    rc == 0,
                    "removing {}: {}",
                    shown.display(),
                    std::io::Error::last_os_error()
                );
                Ok(())
            }
            _ => Err(anyhow::anyhow!("opening {}: {e}", shown.display())),
        };
    }
    if mount_of(fd) != Some(mount) {
        // SAFETY: closing our own fd.
        unsafe { libc::close(fd) };
        anyhow::bail!(
            "{} is on another filesystem (mounted during the delete); stopped there",
            shown.display()
        );
    }
    // List the entries first, then delete them, through this fd only.
    let names = match list_dir_fd(fd) {
        Ok(n) => n,
        Err(e) => {
            // SAFETY: closing our own fd.
            unsafe { libc::close(fd) };
            return Err(e.context(format!("listing {}", shown.display())));
        }
    };
    let mut result = Ok(());
    for n in &names {
        let child = shown.join(std::ffi::OsStr::new(
            std::str::from_utf8(n.to_bytes()).unwrap_or("?"),
        ));
        if let Err(e) = rm_at(fd, n, mount, &child, depth + 1) {
            result = Err(e);
            break;
        }
    }
    // SAFETY: closing our own fd.
    unsafe { libc::close(fd) };
    result?;
    // SAFETY: removing the now-empty directory inside our open parent.
    let rc = unsafe { libc::unlinkat(parent, name.as_ptr(), libc::AT_REMOVEDIR) };
    anyhow::ensure!(
        rc == 0,
        "removing {}: {}",
        shown.display(),
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// The entry names of an open directory (without . and ..), read through a
/// duplicate of `fd`; `fd` itself stays open and owned by the caller. Every
/// descriptor this opens is closed again, also when listing fails.
fn list_dir_fd(fd: libc::c_int) -> Result<Vec<std::ffi::CString>> {
    use std::ffi::CStr;
    // SAFETY: dup of a descriptor the caller keeps open.
    let copy = unsafe { libc::dup(fd) };
    anyhow::ensure!(copy >= 0, "dup: {}", std::io::Error::last_os_error());
    // SAFETY: fdopendir takes ownership of `copy` only when it succeeds.
    let d = unsafe { libc::fdopendir(copy) };
    if d.is_null() {
        let e = std::io::Error::last_os_error();
        // SAFETY: fdopendir failed, so `copy` is still ours to close.
        unsafe { libc::close(copy) };
        anyhow::bail!("{e}");
    }
    let mut names = Vec::new();
    loop {
        // SAFETY: d is a valid DIR*.
        let e = unsafe { libc::readdir(d) };
        if e.is_null() {
            break;
        }
        // SAFETY: d_name is NUL-terminated within the dirent.
        let n = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) };
        if n.to_bytes() != b"." && n.to_bytes() != b".." {
            names.push(n.to_owned());
        }
    }
    // SAFETY: closing the DIR* we opened (this closes `copy`).
    unsafe { libc::closedir(d) };
    Ok(names)
}

/// Open the directory `dir` without following a symlink anywhere on the
/// way: every component is opened with O_NOFOLLOW from `/`, so no part of
/// the path can be swapped for a link to somewhere else while dux works.
pub fn open_dir_nofollow(dir: &Path) -> Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;
    anyhow::ensure!(
        dir.is_absolute(),
        "{} is not an absolute path",
        dir.display()
    );
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: a valid NUL-terminated path; the fd is owned below.
    let fd = unsafe { libc::open(c"/".as_ptr(), flags) };
    anyhow::ensure!(fd >= 0, "opening /: {}", std::io::Error::last_os_error());
    // SAFETY: fd was just opened and is owned by nothing else.
    let mut cur = unsafe { OwnedFd::from_raw_fd(fd) };
    for c in dir.components() {
        match c {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(n) => {
                let cn = CString::new(n.as_bytes())?;
                // SAFETY: cur is an open directory; cn is NUL-terminated.
                let fd = unsafe {
                    libc::openat(std::os::fd::AsRawFd::as_raw_fd(&cur), cn.as_ptr(), flags)
                };
                anyhow::ensure!(
                    fd >= 0,
                    "{}: {} (a symlink on the way is refused; use the real path)",
                    dir.display(),
                    std::io::Error::last_os_error()
                );
                // SAFETY: as above.
                cur = unsafe { OwnedFd::from_raw_fd(fd) };
            }
            _ => anyhow::bail!("{} must not contain ..", dir.display()),
        }
    }
    Ok(cur)
}

pub(crate) fn fstatat_nofollow(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::CStr,
) -> std::io::Result<libc::stat> {
    use std::os::fd::AsRawFd;
    // SAFETY: stat is plain data; dir is open; name is NUL-terminated.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let r = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if r == 0 {
        Ok(st)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub(crate) fn split_parent(path: &Path) -> Result<(PathBuf, std::ffi::CString)> {
    use std::os::unix::ffi::OsStrExt;
    let name = path
        .file_name()
        .with_context(|| format!("{} has no file name", path.display()))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("/"));
    Ok((
        parent.to_path_buf(),
        std::ffi::CString::new(name.as_bytes())?,
    ))
}

/// Remove one regular file that no process has open, through its parent
/// directory handle (never through a symlink).
pub fn remove_file_beneath(path: &Path) -> Result<()> {
    remove_file_beneath_checked(path, None)
}

/// As `remove_file_beneath`; with `expect`, the no-follow stat of the name
/// must also show the planned identity (device, inode, mtime, size, and one
/// link where the plan promised it), both before the open-file check and
/// immediately before the unlink.
fn remove_file_beneath_checked(path: &Path, expect: Option<&PlannedFile>) -> Result<()> {
    use std::os::fd::AsRawFd;
    let (parent, name) = split_parent(path)?;
    let dir = open_dir_nofollow(&parent)?;
    let st = fstatat_nofollow(&dir, &name).with_context(|| format!("{}", path.display()))?;
    anyhow::ensure!(
        st.st_mode & libc::S_IFMT == libc::S_IFREG,
        "{} is no longer a regular file",
        path.display()
    );
    if let Some(f) = expect {
        f.matches(&st)?;
    }
    let open = open_files();
    crate::refuse_unless!(
        open.as_ref()
            .is_some_and(|s| !s.contains(&(st.st_dev, st.st_ino))),
        "{} may be open (cannot scan /proc); skipped",
        path.display()
    );
    // Re-check identity immediately before unlinking: a file swapped in at
    // this name between planning and now must not be removed.
    let now = fstatat_nofollow(&dir, &name).with_context(|| format!("{}", path.display()))?;
    crate::refuse_unless!(
        now.st_dev == st.st_dev && now.st_ino == st.st_ino,
        "{} changed while planning; skipped",
        path.display()
    );
    if let Some(f) = expect {
        f.matches(&now)?;
    }
    // SAFETY: dir is open; name is NUL-terminated.
    let r = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    anyhow::ensure!(
        r == 0,
        "removing {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// Keep the last `keep` bytes in `<path>.dux-tail` and truncate the log in
/// place, so the writer keeps its file handle and nothing breaks.
///
/// Everything goes through the parent directory's handle: the log is opened
/// with O_NOFOLLOW and must have one link (a hard link to another file is
/// refused); the tail is always a new file (O_EXCL), never one already there.
pub fn tail_and_truncate(path: &Path, keep: u64) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    let (parent, name) = split_parent(path)?;
    let dir = open_dir_nofollow(&parent)?;
    // SAFETY: dir is open; name is NUL-terminated; the fd is owned below.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    anyhow::ensure!(
        fd >= 0,
        "opening {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    // SAFETY: fd was just opened and is owned by nothing else.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    let m = f.metadata()?;
    anyhow::ensure!(m.is_file(), "{} is not a regular file", path.display());
    crate::refuse_unless!(
        m.nlink() == 1,
        "{} has {} hard links; it may be another file under this name, skipped",
        path.display(),
        m.nlink()
    );
    let len = m.len();
    // A database, archive or other binary that slipped into the plan must not
    // be truncated: text logs never contain a NUL byte near their start.
    if len > 0 {
        f.seek(SeekFrom::Start(0))?;
        let mut probe = Vec::new();
        Read::take(&mut f, 8192).read_to_end(&mut probe)?;
        anyhow::ensure!(
            !probe.contains(&0),
            "{} contains binary data; not truncating",
            path.display()
        );
    }
    let start = len.saturating_sub(keep);
    f.seek(SeekFrom::Start(start))?;
    let want = len - start;
    let mut tail = Vec::with_capacity(want as usize);
    let got = Read::take(&mut f, want).read_to_end(&mut tail)?;
    anyhow::ensure!(
        got as u64 == want,
        "{} changed size while reading; not truncating",
        path.display()
    );
    // The copy gets the log's own owner and mode (logs are often 0640
    // root:adm). A file already at the tail name is replaced, never reused.
    let tail_path = tail_path(path);
    let (_, tname) = split_parent(&tail_path)?;
    if let Ok(old) = fstatat_nofollow(&dir, &tname) {
        anyhow::ensure!(
            old.st_mode & libc::S_IFMT != libc::S_IFDIR,
            "{} exists and is a folder",
            tail_path.display()
        );
        // SAFETY: dir is open; tname is NUL-terminated.
        let r = unsafe { libc::unlinkat(dir.as_raw_fd(), tname.as_ptr(), 0) };
        anyhow::ensure!(
            r == 0,
            "replacing {}: {}",
            tail_path.display(),
            std::io::Error::last_os_error()
        );
    }
    {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: as above; O_EXCL makes this a new file or an error.
        let tfd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                tname.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        anyhow::ensure!(
            tfd >= 0,
            "creating {}: {}",
            tail_path.display(),
            std::io::Error::last_os_error()
        );
        // SAFETY: tfd was just created and is owned by nothing else.
        let mut t = unsafe { std::fs::File::from_raw_fd(tfd) };
        // If the owner cannot be copied (not root), the copy stays private (0600).
        if std::os::unix::fs::fchown(&t, Some(m.uid()), Some(m.gid())).is_ok() {
            t.set_permissions(std::fs::Permissions::from_mode(m.mode() & 0o7777 & !0o111))?;
        }
        t.write_all(&tail)?;
        t.sync_all()?;
    }
    // Make the new tail's directory entry durable before truncating: a power
    // loss must not leave an empty log and no saved tail.
    // SAFETY: dir is an open directory fd.
    let _ = unsafe { libc::fsync(dir.as_raw_fd()) };
    f.set_len(0)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logrotate_is_forced_only_for_configs_that_stay_in_safe_places() {
        let r = tmp("lrsafe");
        put(&r.join("var/log/app/app.log"), 3 << 20, 0);
        std::fs::create_dir_all(r.join("etc/logrotate.d")).unwrap();
        let log = r.join("var/log/app/app.log");
        for (conf, forced) in [
            ("/var/log/app/*.log {\n daily\n}\n", true),
            ("/var/log/app/*.log /srv/data/*.log {\n daily\n}\n", false),
            (
                "/var/log/app/*.log /var/log/mysql/*.log {\n daily\n}\n",
                false,
            ),
            (
                "/var/log/app/*.log /var/log/audit/*.log {\n daily\n}\n",
                false,
            ),
        ] {
            std::fs::write(r.join("etc/logrotate.d/app"), conf).unwrap();
            assert_eq!(logrotate_config_for(&r, &log).is_some(), forced, "{conf}");
        }
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn a_build_folder_reached_through_a_symlink_is_never_deleted() {
        let d = tmp("treeswap");
        let other = d.join("srv/bob/app");
        std::fs::create_dir_all(other.join("node_modules/x")).unwrap();
        std::fs::write(other.join("package.json"), b"{}").unwrap();
        std::fs::write(other.join("node_modules/x/keep.js"), b"k").unwrap();
        std::fs::create_dir_all(d.join("home/alice/code")).unwrap();
        // alice's project folder swapped for a link to bob's app
        std::os::unix::fs::symlink(&other, d.join("home/alice/code/proj")).unwrap();
        assert!(remove_tree(&d.join("home/alice/code/proj/node_modules")).is_err());
        assert!(other.join("node_modules/x/keep.js").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn file_actions_never_follow_a_swapped_symlink_or_hard_link() {
        let d = tmp("swap");
        let victim = d.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("x.log.1"), b"victim rotated").unwrap();
        std::fs::write(victim.join("secret"), b"do not touch").unwrap();
        // A folder on the way replaced by a symlink to somewhere else.
        std::os::unix::fs::symlink(&victim, d.join("logs")).unwrap();
        assert!(remove_file_beneath(&d.join("logs/x.log.1")).is_err());
        assert!(tail_and_truncate(&d.join("logs/secret"), 4).is_err());
        assert!(victim.join("x.log.1").exists());
        assert_eq!(
            std::fs::read(victim.join("secret")).unwrap(),
            b"do not touch"
        );
        // The file itself a symlink: refused.
        let real = d.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(victim.join("secret"), real.join("app.log")).unwrap();
        assert!(tail_and_truncate(&real.join("app.log"), 4).is_err());
        assert_eq!(
            std::fs::read(victim.join("secret")).unwrap(),
            b"do not touch"
        );
        // A hard link to another file under a log's name: refused.
        std::fs::hard_link(victim.join("secret"), real.join("hl.log")).unwrap();
        assert!(tail_and_truncate(&real.join("hl.log"), 4).is_err());
        assert_eq!(
            std::fs::read(victim.join("secret")).unwrap(),
            b"do not touch"
        );
        // A planted .dux-tail (hard link to the victim) is replaced, not written.
        std::fs::write(real.join("w.log"), b"0123456789").unwrap();
        std::fs::hard_link(victim.join("secret"), real.join("w.log.dux-tail")).unwrap();
        tail_and_truncate(&real.join("w.log"), 4).unwrap();
        assert_eq!(
            std::fs::read(victim.join("secret")).unwrap(),
            b"do not touch"
        );
        assert_eq!(std::fs::read(real.join("w.log.dux-tail")).unwrap(), b"6789");
        assert_eq!(std::fs::metadata(real.join("w.log")).unwrap().len(), 0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn same_fs_delete_removes_trees_and_never_follows_symlinks() {
        let d = tmp("samefs");
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"k").unwrap();
        let t = d.join("tree");
        std::fs::create_dir_all(t.join("a/b/c")).unwrap();
        std::fs::write(t.join("a/b/c/f"), b"x").unwrap();
        std::fs::write(t.join("top"), b"y").unwrap();
        std::os::unix::fs::symlink(&outside, t.join("a/link")).unwrap();
        remove_dir_same_fs(&t).unwrap();
        assert!(!t.exists());
        assert!(
            outside.join("keep").exists(),
            "a symlink inside is removed as a link, never followed"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn same_fs_delete_stops_at_a_mounted_filesystem() {
        // Only meaningful as root with /dev/shm (tmpfs) available.
        if unsafe { libc::geteuid() } != 0 || !Path::new("/dev/shm").is_dir() {
            return;
        }
        let d = tmp("mountmid");
        let t = d.join("tree");
        std::fs::create_dir_all(t.join("sub/mnt")).unwrap();
        std::fs::write(t.join("sub/file"), b"x").unwrap();
        // A bind mount of a folder on the SAME disk: same device, other mount.
        let src = d.join("elsewhere");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("precious"), b"p").unwrap();
        let ok = std::process::Command::new("mount")
            .args(["--bind"])
            .arg(&src)
            .arg(t.join("sub/mnt"))
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            let r = remove_dir_same_fs(&t);
            let _ = std::process::Command::new("umount")
                .arg(t.join("sub/mnt"))
                .status();
            assert!(r.is_err(), "must stop at the mount");
            assert!(
                src.join("precious").exists(),
                "nothing on the other filesystem is deleted"
            );
        }
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dux-cleanup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(p: &Path, bytes: usize, age_days: i64) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![b'x'; bytes]).unwrap();
        let t = crate::util::now_secs() - age_days * 86_400;
        let ts = [libc::timespec {
            tv_sec: t,
            tv_nsec: 0,
        }; 2];
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: valid path and timespec array.
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) };
    }

    #[test]
    fn remove_tree_only_takes_build_output_folders() {
        let r = tmp("rmtree");
        std::fs::create_dir_all(r.join("proj/node_modules/a/b")).unwrap();
        std::fs::write(r.join("proj/node_modules/a/b/f.js"), b"x").unwrap();
        std::fs::create_dir_all(r.join("proj/src")).unwrap();
        std::os::unix::fs::symlink(r.join("proj/src"), r.join("proj/dist")).unwrap();
        assert!(
            remove_tree(&r.join("proj/src")).is_err(),
            "not a build-output name"
        );
        assert!(
            remove_tree(&r.join("proj/dist")).is_err(),
            "symlinks are refused"
        );
        remove_tree(&r.join("proj/node_modules")).unwrap();
        assert!(!r.join("proj/node_modules").exists());
        assert!(r.join("proj/src").exists());
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn user_deletes_refuse_system_and_top_level_paths() {
        for p in [
            "/",
            "/home",
            "/root",
            "/tmp",
            "/var",
            "/var/log",
            "/etc/nginx",
            "/usr/bin/x",
            "/boot/vmlinuz",
            "/var/lib/dpkg/status",
        ] {
            assert!(system_path(p), "{p} must be refused");
        }
        for p in [
            "/home/ann/Downloads/big.iso",
            "/srv/app/cache",
            "/var/log/app/old.log",
            "/root/tmp/x",
        ] {
            assert!(!system_path(p), "{p} may be deleted by the user");
        }
    }

    #[test]
    fn rotated_names() {
        assert_eq!(rotated_base("syslog.1").as_deref(), Some("syslog"));
        assert_eq!(rotated_base("syslog.2.gz").as_deref(), Some("syslog"));
        assert_eq!(
            rotated_base("dpkg.log-20261120.gz").as_deref(),
            Some("dpkg.log")
        );
        assert_eq!(rotated_base("app.log.old").as_deref(), Some("app.log"));
        assert_eq!(rotated_base("error.log.gz").as_deref(), Some("error.log"));
        assert_eq!(rotated_base("syslog"), None);
        assert_eq!(rotated_base("kern.log"), None);
        assert_eq!(rotated_base("v1.2-beta"), None);
    }

    #[test]
    fn protected_logs_are_recognised() {
        assert!(is_protected(Path::new("auth.log.1")));
        assert!(is_protected(Path::new("audit/audit.log.3")));
        assert!(is_protected(Path::new("btmp.1")));
        assert!(!is_protected(Path::new("syslog.1")));
        assert!(!is_protected(Path::new("nginx/access.log.2.gz")));
        assert!(is_protected(Path::new("mysql/error.log.1")));
        assert!(is_protected(Path::new("postgresql/postgresql-16-main.log")));
        assert!(is_protected(Path::new("mail.log.2.gz")));
        assert!(is_protected(Path::new("kern.log")));
        assert!(
            !is_protected(Path::new("mailman-web/x.log")),
            "a prefix only, not any word"
        );
    }

    #[test]
    fn binary_logs_are_never_truncated() {
        let r = tmp("binary");
        std::fs::create_dir_all(r.join("var/log/journal/abc")).unwrap();
        std::fs::write(
            r.join("var/log/journal/abc/system.journal"),
            vec![0u8; 3 << 20],
        )
        .unwrap();
        std::fs::write(
            r.join("var/log/journal/abc/system@x.journal~"),
            vec![0u8; 3 << 20],
        )
        .unwrap();
        let o = Options {
            level: 2,
            root: r.clone(),
            big_log: 1 << 20,
            used_pct: 95.0,
            ..Options::default()
        };
        assert!(plan(&o).is_empty(), "journal files are never planned");
        let item = Item {
            level: 2,
            what: "x".into(),
            action: Action::TailAndTruncate {
                path: r.join("var/log/journal/abc/system.journal"),
                keep: 1,
            },
            provenance: Provenance::Unprovenanced,
            frees: 1,
        };
        assert!(apply(&item).is_err(), "apply refuses too");
        assert_eq!(
            std::fs::metadata(r.join("var/log/journal/abc/system.journal"))
                .unwrap()
                .len(),
            3 << 20
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn globbing() {
        assert!(glob_match(
            "/var/log/nginx/*.log",
            "/var/log/nginx/access.log"
        ));
        assert!(!glob_match(
            "/var/log/nginx/*.log",
            "/var/log/nginx/sub/access.log"
        ));
        assert!(glob_match("/var/log/syslog", "/var/log/syslog"));
        assert!(!glob_match("/var/log/sys", "/var/log/syslog"));
    }

    #[test]
    fn level_two_plan_keeps_newest_three_and_never_touches_protected() {
        let r = tmp("plan");
        for i in 1..=6 {
            put(
                &r.join(format!("var/log/syslog.{i}.gz")),
                1000 * i,
                i as i64,
            );
        }
        put(&r.join("var/log/auth.log.1"), 5000, 10);
        put(&r.join("var/log/auth.log.2.gz"), 5000, 11);
        put(&r.join("var/log/syslog"), 2000, 0);
        put(&r.join("var/log/nginx/access.log.1"), 3000, 2);
        let o = Options {
            level: 2,
            root: r.clone(),
            ..Options::default()
        };
        let items = plan(&o);
        let removed: Vec<String> = items
            .iter()
            .filter_map(|i| match &i.action {
                Action::Remove { path } => {
                    Some(path.file_name().unwrap().to_string_lossy().into_owned())
                }
                _ => None,
            })
            .collect();
        let mut sorted = removed.clone();
        sorted.sort();
        assert_eq!(
            sorted,
            vec!["syslog.4.gz", "syslog.5.gz", "syslog.6.gz"],
            "oldest three of six go: {removed:?}"
        );
        assert!(!removed.iter().any(|n| n.starts_with("auth")));
        assert!(
            !removed.contains(&"access.log.1".to_string()),
            "only one rotated file of access.log: kept"
        );
        assert!(
            !items
                .iter()
                .any(|i| matches!(i.action, Action::TailAndTruncate { .. })),
            "disk not full: active logs left alone"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn logrotate_configs_with_scripts_or_escapes_are_refused() {
        let r = tmp("lrguard");
        put(&r.join("var/log/app.log"), 1000, 0);
        let d = r.join("etc/logrotate.d");
        std::fs::create_dir_all(&d).unwrap();
        let log = r.join("var/log/app.log");
        let w = |s: &str| std::fs::write(d.join("app"), s).unwrap();
        // Script directives would run as root under `logrotate -f`.
        w("/var/log/app.log {\n daily\n postrotate\n  /bin/true\n endscript\n}\n");
        assert!(logrotate_config_for(&r, &log).is_none());
        // ".." can escape /var/log once resolved.
        w("/var/log/../log/app.log {\n}\n");
        assert!(logrotate_config_for(&r, &log).is_none());
        // A pure rotation config is still used.
        w("/var/log/app.log {\n daily\n}\n");
        assert!(logrotate_config_for(&r, &log).is_some());
        // A symlinked config is never followed.
        std::fs::remove_file(d.join("app")).unwrap();
        std::fs::write(r.join("outside"), "/var/log/app.log {\n}\n").unwrap();
        std::os::unix::fs::symlink(r.join("outside"), d.join("app")).unwrap();
        assert!(logrotate_config_for(&r, &log).is_none());
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn big_active_logs_only_when_disk_is_full_and_logrotate_wins() {
        let r = tmp("big");
        put(&r.join("var/log/app/app.log"), 3 << 20, 0);
        put(&r.join("var/log/nginx/access.log"), 3 << 20, 0);
        put(&r.join("var/log/small.log"), 1000, 0);
        put(&r.join("var/log/auth.log"), 3 << 20, 0);
        std::fs::create_dir_all(r.join("etc/logrotate.d")).unwrap();
        std::fs::write(
            r.join("etc/logrotate.d/nginx"),
            "/var/log/nginx/*.log {\n daily\n}\n",
        )
        .unwrap();
        let o = Options {
            level: 2,
            root: r.clone(),
            big_log: 1 << 20,
            tail_keep: 1 << 20,
            used_pct: 92.0,
            ..Options::default()
        };
        let items = plan(&o);
        let mut kinds: Vec<String> = items
            .iter()
            .map(|i| match &i.action {
                Action::Run { program, .. } => program.clone(),
                Action::TailAndTruncate { path, .. } => {
                    format!("tail:{}", path.file_name().unwrap().to_string_lossy())
                }
                Action::Remove { path } => format!("rm:{}", path.display()),
                Action::RemoveTree { path } => format!("rmtree:{}", path.display()),
                Action::RemoveFiles { paths } => {
                    format!("remove_files:{}", paths.len())
                }
                Action::RemovePicked { path, .. } => format!("picked:{}", path.display()),
                Action::RemoveDuplicate { path, .. } => format!("dup:{}", path.display()),
                Action::Log(op) => op.label(),
            })
            .collect();
        kinds.sort();
        assert_eq!(kinds, vec!["logrotate", "tail:app.log"], "{kinds:?}");
        let o2 = Options {
            used_pct: 50.0,
            ..o
        };
        assert!(
            plan(&o2).is_empty(),
            "below 80% full nothing active is touched"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn a_data_file_in_a_logs_folder_is_never_truncated() {
        let r = tmp("datalog");
        let logs = r.join("app/logs");
        put(&logs.join("queue.sqlite"), 3 << 20, 0);
        put(&logs.join("app.log"), 3 << 20, 0);
        let o = Options {
            level: 2,
            root: r.clone(),
            big_log: 1 << 20,
            tail_keep: 1 << 20,
            used_pct: 92.0,
            logs_min_used_pct: 0.0,
            ..Options::default()
        };
        let items = log_items(&o, &logs, None, &HashSet::new());
        assert!(
            items.iter().any(|i| matches!(
                &i.action,
                Action::TailAndTruncate { path, .. } if path.ends_with("app.log")
            )),
            "a real log is still offered"
        );
        assert!(
            !items.iter().any(|i| matches!(
                &i.action,
                Action::TailAndTruncate { path, .. } if path.ends_with("queue.sqlite")
            )),
            "a database in a logs folder must not be truncated"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn truncate_refuses_a_binary_file() {
        let r = tmp("binprobe");
        let p = r.join("blob.log");
        std::fs::write(&p, vec![0u8; 100_000]).unwrap();
        assert!(tail_and_truncate(&p, 1000).is_err());
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 100_000);
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn tail_and_truncate_keeps_the_end_and_the_handle() {
        let r = tmp("tail");
        let p = r.join("app.log");
        let body: Vec<u8> = (0..100_000u32)
            .flat_map(|i| format!("line {i}\n").into_bytes())
            .collect();
        std::fs::write(&p, &body).unwrap();
        let mut writer = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        tail_and_truncate(&p, 1000).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
        let tail = std::fs::read(r.join("app.log.dux-tail")).unwrap();
        assert_eq!(tail.len(), 1000);
        assert!(tail.ends_with(b"line 99999\n"));
        use std::io::Write;
        writer.write_all(b"after\n").unwrap();
        assert_eq!(
            std::fs::read(&p).unwrap(),
            b"after\n",
            "writer keeps working after truncate"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn level_three_removes_only_old_dumps_beyond_the_newest_five() {
        let r = tmp("core");
        for i in 0..8 {
            put(&r.join(format!("var/crash/core.{i}")), 10_000, 20 + i);
        }
        put(&r.join("var/crash/core.recent"), 10_000, 1);
        let o = Options {
            level: 3,
            root: r.clone(),
            ..Options::default()
        };
        let n = plan(&o)
            .iter()
            .filter(|i| i.what.contains("core dump"))
            .count();
        assert_eq!(
            n, 4,
            "9 dumps, newest 5 kept, the other 4 are older than 14 days"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn open_files_are_never_planned_for_removal() {
        let r = tmp("open");
        for i in 1..=5 {
            put(&r.join(format!("var/log/x.log.{i}")), 1000, i as i64);
        }
        let _held = std::fs::File::open(r.join("var/log/x.log.5")).unwrap();
        let o = Options {
            level: 2,
            root: r.clone(),
            ..Options::default()
        };
        let removed: Vec<PathBuf> = plan(&o)
            .into_iter()
            .filter_map(|i| {
                if let Action::Remove { path } = i.action {
                    Some(path)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            removed,
            vec![r.join("var/log/x.log.4")],
            "x.log.5 is open, so only x.log.4 goes"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    fn planned(p: &Path) -> PlannedFile {
        let m = std::fs::symlink_metadata(p).unwrap();
        PlannedFile {
            path: p.to_path_buf(),
            dev: m.dev(),
            ino: m.ino(),
            mtime: m.mtime(),
            size: m.len(),
            single_link: true,
        }
    }

    fn files_item(paths: Vec<PlannedFile>) -> Item {
        Item {
            level: 4,
            what: "selective".into(),
            action: Action::RemoveFiles { paths },
            frees: 1,
            provenance: Provenance::Unprovenanced,
        }
    }

    /// Records of this thread's test audit log, as JSON values.
    fn audit_lines(log: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn a_same_name_replacement_is_never_removed_by_a_selective_batch() {
        let d = tmp("replace");
        set_test_audit_log(Some(d.join("audit.log")));
        let f = d.join("old.crate");
        std::fs::write(&f, vec![b'x'; 100]).unwrap();
        let plan = planned(&f);
        // Replaced by a new file of the same name (another inode).
        std::fs::remove_file(&f).unwrap();
        std::fs::write(&f, b"new and precious").unwrap();
        assert!(apply(&files_item(vec![plan.clone()])).is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"new and precious");
        assert!(check(&files_item(vec![plan])).is_err(), "dry run agrees");
        // Same inode, changed in place (size and mtime): refused too.
        let g = d.join("inplace.crate");
        std::fs::write(&g, vec![b'x'; 100]).unwrap();
        let plan = planned(&g);
        std::fs::write(&g, vec![b'y'; 300]).unwrap();
        assert!(apply(&files_item(vec![plan])).is_err());
        assert!(g.exists());
        // A second hard link where one was promised: refused.
        let h = d.join("linked.crate");
        std::fs::write(&h, b"h").unwrap();
        let plan = planned(&h);
        std::fs::hard_link(&h, d.join("other-name")).unwrap();
        assert!(apply(&files_item(vec![plan])).is_err());
        assert!(h.exists());
        // The planned file itself is removed.
        let k = d.join("keep-plan.crate");
        std::fs::write(&k, b"k").unwrap();
        let plan = planned(&k);
        assert!(check(&files_item(vec![plan.clone()]))
            .unwrap()
            .contains("1 selected files"));
        apply(&files_item(vec![plan])).unwrap();
        assert!(!k.exists());
        set_test_audit_log(None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_partial_batch_is_audited_with_its_counts() {
        let d = tmp("partial");
        let log = d.join("audit.log");
        set_test_audit_log(Some(log.clone()));
        let a = d.join("a.crate");
        let b = d.join("b.crate");
        let c = d.join("c.crate");
        for f in [&a, &b, &c] {
            std::fs::write(f, b"x").unwrap();
        }
        let plan = vec![planned(&a), planned(&b), planned(&c)];
        // b disappears before the batch: a goes, b fails, c is skipped.
        std::fs::remove_file(&b).unwrap();
        assert!(apply(&files_item(plan)).is_err());
        assert!(!a.exists() && c.exists());
        let recs = audit_lines(&log);
        assert_eq!(recs.len(), 2, "{recs:?}");
        assert_eq!(recs[0]["phase"], "intent");
        assert_eq!(recs[0]["planned"], 3);
        assert_eq!(recs[1]["phase"], "result");
        assert_eq!(recs[1]["ok"], false);
        assert_eq!(recs[1]["completed"], 1);
        assert_eq!(recs[1]["failed"], 1);
        assert_eq!(recs[1]["skipped"], 1);
        set_test_audit_log(None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nothing_changes_when_the_audit_log_cannot_be_written() {
        let d = tmp("noaudit");
        // The log's folder is a regular file: the log cannot be opened.
        std::fs::write(d.join("notadir"), b"").unwrap();
        set_test_audit_log(Some(d.join("notadir/audit.log")));
        let f = d.join("x.log.1");
        std::fs::write(&f, b"x").unwrap();
        let r = apply(&Item {
            level: 2,
            what: "x".into(),
            action: Action::Remove { path: f.clone() },
            frees: 1,
            provenance: Provenance::Unprovenanced,
        });
        let e = r.unwrap_err();
        assert!(e.downcast_ref::<crate::util::Refused>().is_some(), "{e:#}");
        assert!(f.exists(), "the change is refused, not made unrecorded");
        assert!(try_audit(serde_json::json!({})).is_err());
        audit(serde_json::json!({})); // best effort: no panic
        set_test_audit_log(None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_kill_switch_stops_every_action_before_anything_is_written() {
        let d = tmp("kill");
        let log = d.join("audit.log");
        set_test_audit_log(Some(log.clone()));
        std::fs::write(d.join("disable-actions"), b"").unwrap();
        set_test_kill_switch(Some(d.join("disable-actions")));
        let f = d.join("x.crate");
        std::fs::write(&f, b"x").unwrap();
        let it = files_item(vec![planned(&f)]);
        assert!(apply(&it).is_err());
        assert!(check(&it).is_err());
        assert!(f.exists());
        assert!(audit_lines(&log).is_empty());
        set_test_kill_switch(None);
        set_test_audit_log(None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_unreadable_process_fd_folder_means_open_files_cannot_be_verified() {
        let d = tmp("fakeproc");
        // A "process" whose fd folder cannot be listed (not a folder).
        std::fs::create_dir_all(d.join("123")).unwrap();
        std::fs::write(d.join("123/fd"), b"").unwrap();
        // An exited process (no fd folder) is fine either way.
        std::fs::create_dir_all(d.join("456")).unwrap();
        std::fs::create_dir_all(d.join("self")).unwrap();
        assert!(scan_open_files(&d, true).is_none(), "strict: cannot verify");
        assert!(scan_open_files(&d, false).is_some_and(|s| s.is_empty()));
        // A readable fd folder with a link to a real file.
        std::fs::remove_file(d.join("123/fd")).unwrap();
        std::fs::create_dir_all(d.join("123/fd")).unwrap();
        std::fs::write(d.join("target"), b"t").unwrap();
        std::os::unix::fs::symlink(d.join("target"), d.join("123/fd/3")).unwrap();
        std::os::unix::fs::symlink(d.join("gone"), d.join("123/fd/4")).unwrap();
        let m = std::fs::metadata(d.join("target")).unwrap();
        let strict = scan_open_files(&d, true).unwrap();
        assert!(strict.contains(&(m.dev(), m.ino())));
        assert!(scan_open_files(&d.join("missing"), true).is_none());
        assert!(!open_now().is_empty() || unsafe { libc::geteuid() } != 0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn listing_a_folder_descriptor_never_leaks_its_copy() {
        use std::os::fd::AsRawFd;
        let d = tmp("fdleak");
        let f = d.join("plain-file");
        std::fs::write(&f, b"x").unwrap();
        let file = std::fs::File::open(&f).unwrap();
        let links_to_f = || {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .flatten()
                .filter(|e| std::fs::read_link(e.path()).is_ok_and(|t| t == f))
                .count()
        };
        assert_eq!(links_to_f(), 1);
        // fdopendir fails on a non-folder descriptor: the dup must be closed.
        assert!(list_dir_fd(file.as_raw_fd()).is_err());
        assert_eq!(links_to_f(), 1, "the duplicate descriptor leaked");
        assert!(list_dir_fd(-1).is_err());
        let dir = std::fs::File::open(&d).unwrap();
        let names = list_dir_fd(dir.as_raw_fd()).unwrap();
        assert_eq!(names, vec![std::ffi::CString::new("plain-file").unwrap()]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn dry_run_checks_every_action_kind_without_changing_anything() {
        let d = tmp("checkall");
        set_test_audit_log(Some(d.join("audit.log")));
        let it = |action: Action| Item {
            level: 3,
            what: "x".into(),
            action,
            frees: 1,
            provenance: Provenance::Unprovenanced,
        };
        let run = |p: &str, a: &[&str]| {
            it(Action::Run {
                program: p.into(),
                args: a.iter().map(|s| s.to_string()).collect(),
            })
        };
        // Commands of unknown reach run only while the host's never-touch
        // list is empty (read here, never written).
        let unscoped_ok = crate::protect::policy_from(Path::new(crate::protect::FILE))
            .is_ok_and(|l| l.is_empty());
        if unscoped_ok {
            assert!(check(&run("true", &[])).unwrap().contains("would run"));
            assert!(check(&run("/bin/true", &[])).unwrap().contains("would run"));
            // runuser: the tool is the first word after env that is no assignment.
            assert!(check(&run(
                "runuser",
                &[
                    "-u",
                    "nobody",
                    "--",
                    "env",
                    "HOME=/x",
                    "dux-no-such-tool-xyz",
                    "cache"
                ]
            ))
            .is_err());
        }
        assert!(check(&run("dux-no-such-tool-xyz", &[])).is_err());
        // A regular file, a log to truncate and a build folder.
        let f = d.join("app.log.1");
        std::fs::write(&f, b"x").unwrap();
        assert!(check(&it(Action::Remove { path: f.clone() }))
            .unwrap()
            .contains("would remove"));
        assert!(check(&it(Action::Remove { path: d.clone() })).is_err());
        let log = d.join("app.log");
        std::fs::write(&log, b"line\n").unwrap();
        let tail = it(Action::TailAndTruncate {
            path: log.clone(),
            keep: 1,
        });
        assert!(check(&tail).unwrap().contains("would empty"));
        std::fs::hard_link(&log, d.join("second-name")).unwrap();
        assert!(check(&tail).is_err(), "hard links refused");
        assert!(check(&it(Action::TailAndTruncate {
            path: d.join("x.journal"),
            keep: 1
        }))
        .is_err());
        assert!(check(&it(Action::TailAndTruncate {
            path: d.clone(),
            keep: 1
        }))
        .is_err());
        let nm = d.join("proj/node_modules");
        std::fs::create_dir_all(nm.join("a")).unwrap();
        std::fs::write(nm.join("a/i.js"), b"x").unwrap();
        assert!(check(&it(Action::RemoveTree { path: nm.clone() }))
            .unwrap()
            .contains("would remove folder"));
        assert!(check(&files_item(Vec::new())).is_err(), "no files selected");
        // Nothing was changed by any check.
        assert!(f.exists() && nm.join("a/i.js").exists());
        assert_eq!(std::fs::read(&log).unwrap(), b"line\n");
        // Apply of a command that fails is audited as failed.
        let log_path = d.join("audit.log");
        if unscoped_ok {
            assert!(apply(&run("false", &[])).is_err());
            let recs = audit_lines(&log_path);
            assert_eq!(recs.last().unwrap()["failed"], 1);
            assert!(apply(&run("true", &[])).is_ok());
            assert_eq!(audit_lines(&log_path).last().unwrap()["completed"], 1);
        }
        // Remove and tree removal through apply, audited.
        apply(&it(Action::Remove { path: f.clone() })).unwrap();
        apply(&it(Action::RemoveTree { path: nm.clone() })).unwrap();
        assert!(!f.exists() && !nm.exists());
        apply(&tail).unwrap_err();
        set_test_audit_log(None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn picked_deletes_check_everything_again_and_refuse_risky_places() {
        let d = tmp("picked");
        set_test_audit_log(Some(d.join("audit.log")));
        let id = |p: &Path| {
            let m = std::fs::symlink_metadata(p).unwrap();
            (m.dev(), m.ino())
        };
        let it = |path: &Path| {
            let (dev, ino) = id(path);
            Item {
                level: 4,
                what: format!("delete {}", path.display()),
                action: Action::RemovePicked {
                    path: path.to_path_buf(),
                    dev,
                    ino,
                },
                frees: 1,
                provenance: Provenance::Unprovenanced,
            }
        };
        let f = d.join("big.bin");
        std::fs::write(&f, vec![1u8; 4096]).unwrap();
        let dir = d.join("old/deep");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a"), b"x").unwrap();
        let (fd, fi) = id(&f);
        assert!(!check_picked(&f, fd, fi).unwrap(), "a file");
        assert!(check_picked(&d.join("old"), id(&d.join("old")).0, id(&d.join("old")).1).unwrap());
        assert!(check(&it(&f)).unwrap().contains("would remove file"));
        // Replaced since it was picked: refused.
        let e = check_picked(&f, fd, fi + 1).unwrap_err();
        assert!(format!("{e:#}").contains("not the entry"), "{e:#}");
        // Relative, through a symlink, never-listed, system: refused.
        assert!(check_picked(Path::new("rel/x"), 1, 1).is_err());
        std::os::unix::fs::symlink(d.join("old"), d.join("link")).unwrap();
        let via = d.join("link/deep");
        let e = check_picked(&via, id(&dir).0, id(&dir).1).unwrap_err();
        assert!(format!("{e:#}").contains("symlink"), "{e:#}");
        let db = d.join("shop.sqlite");
        std::fs::write(&db, b"x").unwrap();
        let e = check_picked(&db, id(&db).0, id(&db).1).unwrap_err();
        assert!(format!("{e:#}").contains("never deleted"), "{e:#}");
        for sys in ["/etc/hostname", "/usr", "/home", "/var/lib/docker"] {
            if let Ok(m) = std::fs::symlink_metadata(sys) {
                let e = check_picked(Path::new(sys), m.dev(), m.ino()).unwrap_err();
                assert!(format!("{e:#}").contains("system"), "{sys}: {e:#}");
            }
        }
        // A mount point (any one on this host that is not a system path).
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        if let Some(mp) = mounts
            .lines()
            .filter_map(|l| l.split(' ').nth(4))
            .map(crate::sentinel::unescape_mount)
            .find(|m| !system_path(m) && !crate::catalog::never(m) && Path::new(m).is_dir())
        {
            if let Ok(m) = std::fs::symlink_metadata(&mp) {
                let r = check_picked(Path::new(&mp), m.dev(), m.ino());
                assert!(r.is_err(), "mount point {mp} refused");
            }
        }
        // Kill switch: nothing applied.
        let kill = d.join("kill");
        std::fs::write(&kill, b"").unwrap();
        set_test_kill_switch(Some(kill));
        assert!(apply(&it(&f)).is_err());
        set_test_kill_switch(None);
        assert!(f.exists());
        // Applied: audited, the file and the folder tree are gone.
        apply(&it(&f)).unwrap();
        apply(&it(&d.join("old"))).unwrap();
        assert!(!f.exists() && !d.join("old").exists());
        let recs = audit_lines(&d.join("audit.log"));
        assert!(recs
            .iter()
            .any(|r| r["action"].as_str().unwrap_or("").contains("RemovePicked")));
        assert_eq!(
            targets(&it(&db)).unwrap(),
            vec![db.clone()],
            "never-touch scope is the path"
        );
        set_test_audit_log(None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn targets_and_never_touch_scope_of_every_action() {
        let f = PlannedFile {
            path: "/srv/c/a.crate".into(),
            dev: 1,
            ino: 2,
            mtime: 3,
            size: 4,
            single_link: true,
        };
        assert_eq!(&*f, Path::new("/srv/c/a.crate"));
        let item = files_item(vec![f]);
        assert_eq!(
            targets(&item).unwrap(),
            vec![PathBuf::from("/srv/c/a.crate")]
        );
        assert_eq!(action_audit_label(&item.action), "remove_files(1 files)");
        let t = Item {
            action: Action::TailAndTruncate {
                path: "/var/log/x.log".into(),
                keep: 1,
            },
            ..item.clone()
        };
        assert_eq!(targets(&t).unwrap().len(), 2, "log and its .dux-tail");
        assert!(is_data_file("backup.tar.xz") && !is_data_file("syslog.2.gz"));
        assert!(is_binary_log(Path::new("/var/log/sysstat/sa01")));
        assert!(has_script("/var/log/x {\n postrotate\n x\n endscript\n}"));
    }
}
