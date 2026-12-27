//! Undo through quarantine (`dux undo`).
//!
//! CAUTION and RISKY deletes, and every file or folder picked by hand in
//! the TUI, are moved (rename(2), never a copy) into
//! `<mountpoint>/.dux-quarantine/<id>/` on their own filesystem and kept
//! for `[quarantine] days` (7 by default). A manifest beside them records
//! where each came from and its owner, mode, mtime and identity, so
//! `dux undo <id>` puts back exactly what was moved, never over anything.
//!
//! SAFE regenerable items (caches, rotated logs, the journal vacuum, Docker
//! prunes, log truncation) and every command are deleted or run as before.
//!
//! Every step goes through directory handles opened without following
//! symlinks (the same care as `cleanup`): a folder swapped for a link
//! while dux works stops the move or the restore instead of reaching
//! somewhere else. Moves, restores and purges are written to the audit log;
//! purges obey `dux actions off`.

use crate::cleanup::{self, Action, Item, PlannedFile};
use crate::fix::Safety;
use crate::util::human;
use anyhow::{Context, Result};
use serde_json::json;
use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

/// The folder at the top of each filesystem that holds its quarantine.
pub const DIR_NAME: &str = ".dux-quarantine";
/// How long quarantined items are kept by default (days).
pub const DEFAULT_DAYS: u64 = 7;
const MANIFEST: &str = "manifest.json";
const SCHEMA: &str = "dux.quarantine/1";

// ------------------------------------------------------------- policy ----

/// What happens to an item that is applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposal {
    /// Deleted (or run) at once, as before.
    Delete,
    /// Moved into the quarantine of its filesystem.
    Quarantine,
}

/// The quarantine rule: CAUTION and RISKY file and folder deletes, and
/// everything picked by hand, are quarantined. Commands, log truncation and
/// SAFE items are not.
pub fn disposal(safety: Safety, action: &Action) -> Disposal {
    match action {
        // Commands, truncation and log maintenance (compress, logrotate
        // rules: undone with `dux logs --remove-rule`) hold nothing.
        Action::Run { .. } | Action::TailAndTruncate { .. } | Action::Log(_) => Disposal::Delete,
        // Untagging an image is a command: nothing to hold.
        Action::RemoveDuplicate { dup, .. }
            if matches!(**dup, crate::dupes::Removal::Tag { .. }) =>
        {
            Disposal::Delete
        }
        Action::RemovePicked { .. } | Action::RemoveDuplicate { .. } => Disposal::Quarantine,
        _ if safety == Safety::Safe => Disposal::Delete,
        _ => Disposal::Quarantine,
    }
}

/// The rating of an item when no suggestion carries it: as `fix::assess`
/// rates it, and a level-4 single-file delete (a big file picked by number)
/// is RISKY.
pub fn default_rating(item: &Item) -> Safety {
    match &item.action {
        Action::Remove { .. } if item.level >= 4 => Safety::Risky,
        Action::RemovePicked { .. } | Action::RemoveDuplicate { .. } => Safety::Risky,
        _ => crate::fix::assess(item.clone()).safety,
    }
}

/// The rating the user was shown for this item: the suggestion with the
/// same action, else `default_rating`.
pub fn rating_in(item: &Item, shown: &[crate::fix::Suggestion]) -> Safety {
    shown
        .iter()
        .find(|s| s.item.as_ref().is_some_and(|i| i.action == item.action))
        .map(|s| s.safety)
        .unwrap_or_else(|| default_rating(item))
}

/// Is `p` inside (or is it) a quarantine folder?
pub fn inside(p: &Path) -> bool {
    p.components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new(DIR_NAME))
}

/// The config keys the quarantine reads, at most every 5 s (screens are
/// drawn often).
fn config_value(key: &str) -> Option<String> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    type Raw = std::collections::HashMap<String, String>;
    static CACHE: Mutex<Option<(Instant, Raw)>> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if c.as_ref()
        .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(5))
    {
        let raw = crate::notify::NotifyConfig::load(Path::new(crate::notify::DEFAULT_CONFIG))
            .map(|c| c.raw)
            .unwrap_or_default();
        *c = Some((Instant::now(), raw));
    }
    c.as_ref().and_then(|(_, r)| r.get(key).cloned())
}

/// `[quarantine] days` from dux.toml (DUX_QUARANTINE_DAYS), else 7.
pub fn configured_days() -> u64 {
    days_from(config_value("DUX_QUARANTINE_DAYS").as_deref())
}

fn days_from(v: Option<&str>) -> u64 {
    v.and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d >= 1.0)
        .map(|d| (d as u64).min(365))
        .unwrap_or(DEFAULT_DAYS)
}

/// The critical level (`[disk] crit_pct`, 95 by default).
pub fn critical_pct() -> f64 {
    config_value("DUX_CRIT_PCT")
        .and_then(|v| v.trim().trim_end_matches('%').parse::<f64>().ok())
        .filter(|x| (0.0..=100.0).contains(x))
        .unwrap_or(95.0)
}

// ------------------------------------------------------------- mounts ----

#[cfg(test)]
static TEST_MOUNTS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Tests: treat `dir` (a temp folder) as a mount point. Without one, tests
/// see no mount at all, so nothing is ever quarantined on the host.
#[cfg(test)]
pub(crate) fn add_test_mount(dir: &Path) {
    TEST_MOUNTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(dir.to_path_buf());
}

/// Local filesystems that can hold a quarantine.
fn local_fs(fstype: &str) -> bool {
    !crate::sentinel::is_remote(fstype)
        && !matches!(
            fstype,
            "proc"
                | "sysfs"
                | "devpts"
                | "devtmpfs"
                | "cgroup"
                | "cgroup2"
                | "pstore"
                | "bpf"
                | "tracefs"
                | "debugfs"
                | "securityfs"
                | "configfs"
                | "fusectl"
                | "mqueue"
                | "hugetlbfs"
                | "autofs"
                | "binfmt_misc"
                | "nsfs"
                | "rpc_pipefs"
                | "efivarfs"
                | "squashfs"
                | "iso9660"
                | "udf"
                | "overlay"
                | "ramfs"
                | "selinuxfs"
                | "nfsd"
        )
}

/// Every local mount point (bind mounts included: a rename never crosses
/// one), longest first.
fn mount_points() -> Vec<PathBuf> {
    #[cfg(test)]
    {
        let mut v = TEST_MOUNTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        v.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
        v
    }
    #[cfg(not(test))]
    {
        let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        mount_points_in(&text)
    }
}

/// The local mount points of a mountinfo text, longest first, no repeats.
fn mount_points_in(text: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mp) = left.split(' ').nth(4) else {
            continue;
        };
        let fstype = right.split(' ').next().unwrap_or("");
        let mp = PathBuf::from(crate::sentinel::unescape_mount(mp));
        if !local_fs(fstype) || mp.starts_with("/proc") || mp.starts_with("/sys") {
            continue;
        }
        if !v.contains(&mp) {
            v.push(mp);
        }
    }
    v.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    v
}

/// The mount point `path` lives under (the longest that contains it).
fn mount_for(path: &Path) -> Option<PathBuf> {
    mount_points().into_iter().find(|m| path.starts_with(m))
}

/// The quarantine folder for the filesystem `path` is on.
pub fn base_for(path: &Path) -> Option<PathBuf> {
    mount_for(path).map(|m| m.join(DIR_NAME))
}

// ------------------------------------------------------ fd primitives ----

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

fn openat_dir(dir: &OwnedFd, name: &CStr) -> std::io::Result<OwnedFd> {
    // SAFETY: dir is open; name is NUL-terminated; the fd is owned below.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: just opened, owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat(fd: &OwnedFd) -> std::io::Result<libc::stat> {
    // SAFETY: stat is plain data; fd is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } == 0 {
        Ok(st)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn mkdirat(dir: &OwnedFd, name: &CStr) -> std::io::Result<()> {
    // SAFETY: dir is open; name is NUL-terminated.
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// rename(2) that never replaces what is at the new name: renameat2 with
/// RENAME_NOREPLACE, or (old kernels and filesystems without it) a check
/// then renameat.
fn rename_noreplace(
    from: &OwnedFd,
    fname: &CStr,
    to: &OwnedFd,
    tname: &CStr,
) -> std::io::Result<()> {
    // SAFETY: both fds are open directories; names are NUL-terminated.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from.as_raw_fd(),
            fname.as_ptr(),
            to.as_raw_fd(),
            tname.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    if !matches!(e.raw_os_error(), Some(libc::ENOSYS) | Some(libc::EINVAL)) {
        return Err(e);
    }
    if cleanup::fstatat_nofollow(to, tname).is_ok() {
        return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
    }
    // SAFETY: as above.
    let r = unsafe {
        libc::renameat(
            from.as_raw_fd(),
            fname.as_ptr(),
            to.as_raw_fd(),
            tname.as_ptr(),
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Write `data` as `name` inside `dir`, atomically (a temp name, fsync,
/// rename), never through a symlink.
fn write_at(dir: &OwnedFd, name: &str, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = cstr(&format!("{name}.new"));
    // SAFETY: dir is open; tmp is NUL-terminated.
    unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
    // SAFETY: as above; O_EXCL makes this a new file.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    anyhow::ensure!(
        fd >= 0,
        "writing {name}: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: just created, owned by nothing else.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    f.write_all(data)?;
    f.sync_all()?;
    let n = cstr(name);
    // SAFETY: as above.
    let r = unsafe { libc::renameat(dir.as_raw_fd(), tmp.as_ptr(), dir.as_raw_fd(), n.as_ptr()) };
    anyhow::ensure!(
        r == 0,
        "writing {name}: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn read_at(dir: &OwnedFd, name: &str) -> Result<String> {
    use std::io::Read;
    let n = cstr(name);
    // SAFETY: dir is open; n is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            n.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    anyhow::ensure!(
        fd >= 0,
        "reading {name}: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: just opened, owned by nothing else.
    let f = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut s = String::new();
    f.take(16 << 20).read_to_string(&mut s)?;
    Ok(s)
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// Open (creating when asked) the quarantine folder of `mount`: a real
/// folder (no symlink), on the mount's own filesystem, owned by this user
/// and writable by nobody else. Anything else is not dux's quarantine.
fn open_base(mount: &Path, create: bool) -> Result<OwnedFd> {
    let m = cleanup::open_dir_nofollow(mount)?;
    let name = cstr(DIR_NAME);
    if create {
        if let Err(e) = mkdirat(&m, &name) {
            anyhow::ensure!(
                e.raw_os_error() == Some(libc::EEXIST),
                "cannot create {}: {e}",
                mount.join(DIR_NAME).display()
            );
        }
    }
    let base = mount.join(DIR_NAME);
    let b = openat_dir(&m, &name).with_context(|| format!("{}", base.display()))?;
    let (ms, bs) = (fstat(&m)?, fstat(&b)?);
    crate::refuse_unless!(
        bs.st_dev == ms.st_dev,
        "{} is on another filesystem; not used",
        base.display()
    );
    crate::refuse_unless!(
        bs.st_uid == euid() && bs.st_mode & 0o022 == 0,
        "{} is not owned by this user or is writable by others; not used",
        base.display()
    );
    Ok(b)
}

/// Create (when missing) the quarantine folder of `mount`, with the same
/// checks as every use: real folder, same filesystem, this user's, mode 700.
pub fn ensure_base(mount: &Path) -> Result<PathBuf> {
    open_base(mount, true)?;
    Ok(mount.join(DIR_NAME))
}

// ----------------------------------------------------------- manifest ----

/// One moved file or folder.
#[derive(Clone, Debug, PartialEq)]
pub struct FileRec {
    /// Its name inside the entry folder ("0", "1"...).
    pub n: usize,
    pub path: PathBuf,
    pub dir: bool,
    pub size: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub dev: u64,
    pub ino: u64,
}

impl FileRec {
    fn from_stat(n: usize, path: &Path, st: &libc::stat, size: u64) -> FileRec {
        FileRec {
            n,
            path: path.to_path_buf(),
            dir: st.st_mode & libc::S_IFMT == libc::S_IFDIR,
            size,
            uid: st.st_uid,
            gid: st.st_gid,
            mode: st.st_mode & 0o7777,
            mtime: st.st_mtime,
            mtime_nsec: st.st_mtime_nsec,
            dev: st.st_dev,
            ino: st.st_ino,
        }
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "n": self.n,
            "path": self.path.to_string_lossy(),
            "kind": if self.dir { "folder" } else { "file" },
            "size": self.size,
            "uid": self.uid,
            "gid": self.gid,
            "mode": self.mode,
            "mtime": self.mtime,
            "mtime_nsec": self.mtime_nsec,
            "dev": self.dev,
            "ino": self.ino,
        })
    }

    fn parse(v: &serde_json::Value) -> Option<FileRec> {
        Some(FileRec {
            n: v["n"].as_u64()? as usize,
            path: PathBuf::from(v["path"].as_str()?),
            dir: v["kind"].as_str()? == "folder",
            size: v["size"].as_u64().unwrap_or(0),
            uid: v["uid"].as_u64()? as u32,
            gid: v["gid"].as_u64()? as u32,
            mode: v["mode"].as_u64()? as u32,
            mtime: v["mtime"].as_i64()?,
            mtime_nsec: v["mtime_nsec"].as_i64().unwrap_or(0),
            dev: v["dev"].as_u64()?,
            ino: v["ino"].as_u64()?,
        })
    }
}

/// One quarantined action.
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    /// The quarantine folder holding it (`<mount>/.dux-quarantine`).
    pub base: PathBuf,
    pub mount: PathBuf,
    pub t: i64,
    pub title: String,
    pub rating: String,
    pub files: Vec<FileRec>,
    pub size: u64,
    /// False when its manifest is missing or unreadable: it can only be
    /// purged.
    pub readable: bool,
}

impl Entry {
    fn manifest(&self) -> serde_json::Value {
        json!({
            "schema": SCHEMA,
            "id": self.id,
            "t": self.t,
            "title": self.title,
            "rating": self.rating,
            "mount": self.mount.to_string_lossy(),
            "size": self.size,
            "files": self.files.iter().map(FileRec::json).collect::<Vec<_>>(),
        })
    }

    pub fn json(&self, now: i64, days: u64) -> serde_json::Value {
        json!({
            "id": self.id,
            "t": self.t,
            "age_seconds": (now - self.t).max(0),
            "expires": self.t + days as i64 * 86_400,
            "title": self.title,
            "rating": self.rating,
            "mount": self.mount.to_string_lossy(),
            "size": self.size,
            "readable": self.readable,
            "files": self.files.iter().map(|f| json!({
                "path": f.path.to_string_lossy(),
                "kind": if f.dir { "folder" } else { "file" },
                "size": f.size,
            })).collect::<Vec<_>>(),
        })
    }

    /// Where it came from, in one phrase.
    pub fn origin_text(&self) -> String {
        match self.files.as_slice() {
            [] => "(unknown: no manifest)".into(),
            [f] => format!(
                "{} ({})",
                f.path.display(),
                if f.dir { "folder" } else { "file" }
            ),
            [f, rest @ ..] => format!("{} and {} more", f.path.display(), rest.len()),
        }
    }
}

fn parse_manifest(text: &str, base: &Path, mount: &Path) -> Option<Entry> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if v["schema"].as_str() != Some(SCHEMA) {
        return None;
    }
    let files: Vec<FileRec> = v["files"]
        .as_array()?
        .iter()
        .map(FileRec::parse)
        .collect::<Option<_>>()?;
    Some(Entry {
        id: v["id"].as_str()?.to_string(),
        base: base.to_path_buf(),
        mount: mount.to_path_buf(),
        t: v["t"].as_i64()?,
        title: v["title"].as_str().unwrap_or("").to_string(),
        rating: v["rating"].as_str().unwrap_or("").to_string(),
        size: files.iter().map(|f| f.size).sum(),
        files,
        readable: true,
    })
}

/// Is `s` a name dux gives an entry (`YYYYMMDD-HHMMSS-xxxx`)?
fn is_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 20
        && b[8] == b'-'
        && b[15] == b'-'
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[16..].iter().all(|c| c.is_ascii_hexdigit())
}

/// `YYYYMMDD-HHMMSS` (UTC) of a Unix time.
fn stamp(t: i64) -> String {
    let (days, secs) = (t.div_euclid(86_400), t.rem_euclid(86_400));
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
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

fn new_id(t: i64, salt: u32) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let x = nanos ^ std::process::id().rotate_left(16) ^ salt.wrapping_mul(0x9e37_79b9);
    format!("{}-{:04x}", stamp(t), (x ^ (x >> 16)) & 0xffff)
}

// ---------------------------------------------------------- listing ----

/// Every quarantine folder on this host: (mount, base), one per folder.
fn bases() -> Vec<(PathBuf, PathBuf)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for m in mount_points() {
        let base = m.join(DIR_NAME);
        let Ok(st) = std::fs::symlink_metadata(&base) else {
            continue;
        };
        use std::os::unix::fs::MetadataExt;
        if st.is_dir() && seen.insert((st.dev(), st.ino())) {
            out.push((m, base));
        }
    }
    out
}

fn entries_in(mount: &Path, base: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    let Ok(b) = open_base(mount, false) else {
        return out;
    };
    let Ok(rd) = std::fs::read_dir(base) else {
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !is_id(&name) {
            continue;
        }
        let Ok(d) = openat_dir(&b, &cstr(&name)) else {
            continue;
        };
        let parsed = read_at(&d, MANIFEST)
            .ok()
            .and_then(|t| parse_manifest(&t, base, mount))
            .filter(|x| x.id == name);
        out.push(parsed.unwrap_or_else(|| Entry {
            t: stamp_time(&name).unwrap_or(0),
            size: cleanup::dir_bytes_pub(&base.join(&name)),
            id: name,
            base: base.to_path_buf(),
            mount: mount.to_path_buf(),
            title: String::new(),
            rating: String::new(),
            files: Vec::new(),
            readable: false,
        }));
    }
    out
}

/// The time an id was made, from its stamp.
fn stamp_time(id: &str) -> Option<i64> {
    let n = |r: std::ops::Range<usize>| id.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0..4)?, n(4..6)?, n(6..8)?);
    let (h, mi, s) = (n(9..11)?, n(11..13)?, n(13..15)?);
    // Days from civil (inverse of `stamp`).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + s)
}

/// Everything in quarantine, newest first.
pub fn list() -> Vec<Entry> {
    let mut v: Vec<Entry> = bases().iter().flat_map(|(m, b)| entries_in(m, b)).collect();
    v.sort_by(|a, b| b.t.cmp(&a.t).then(b.id.cmp(&a.id)));
    v
}

/// The entry an id (or a unique start of one) names.
pub fn find(id: &str) -> Result<Entry> {
    let all = list();
    if let Some(e) = all.iter().find(|e| e.id == id) {
        return Ok(e.clone());
    }
    let hits: Vec<&Entry> = all.iter().filter(|e| e.id.starts_with(id)).collect();
    match hits.as_slice() {
        [e] if !id.is_empty() => Ok((*e).clone()),
        [] | [_] => anyhow::bail!("nothing in quarantine has the id {id}; dux undo lists them"),
        _ => anyhow::bail!(
            "{id} matches {} entries ({}); give more of the id",
            hits.len(),
            hits.iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Per filesystem: (mount, bytes, entries, oldest time).
pub fn summary() -> Vec<(PathBuf, u64, usize, i64)> {
    let mut out: Vec<(PathBuf, u64, usize, i64)> = Vec::new();
    for e in list() {
        match out.iter_mut().find(|x| x.0 == e.mount) {
            Some(x) => {
                x.1 += e.size;
                x.2 += 1;
                x.3 = x.3.min(e.t);
            }
            None => out.push((e.mount.clone(), e.size, 1, e.t)),
        }
    }
    out
}

/// "Quarantine: 3.2 GiB, 4 items, oldest 2d" for every filesystem, or None.
pub fn summary_text(now: i64) -> Option<String> {
    let s = summary();
    if s.is_empty() {
        return None;
    }
    let bytes: u64 = s.iter().map(|x| x.1).sum();
    let n: usize = s.iter().map(|x| x.2).sum();
    let oldest = s.iter().map(|x| x.3).min().unwrap_or(now);
    Some(format!(
        "Quarantine: {}, {n} item{}, oldest {}",
        human(bytes as i64),
        if n == 1 { "" } else { "s" },
        crate::insight::age_text(oldest, now)
    ))
}

/// `summary_text`, read at most every 5 s (for screens drawn often).
pub fn summary_cached() -> Option<String> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, v)) = c.as_ref() {
        if at.elapsed() < Duration::from_secs(5) {
            return v.clone();
        }
    }
    let v = summary_text(crate::util::now_secs());
    *c = Some((Instant::now(), v.clone()));
    v
}

/// Lines for `dux doctor`: the quarantine of each filesystem.
pub fn doctor_lines(now: i64) -> Vec<String> {
    let days = configured_days();
    summary()
        .into_iter()
        .map(|(m, b, n, oldest)| {
            format!(
                "{:>11}  {}: {n} item{}, oldest {} (kept {days} days; dux undo lists them)",
                human(b as i64),
                m.display(),
                if n == 1 { "" } else { "s" },
                crate::insight::age_text(oldest, now)
            )
        })
        .collect()
}

// ------------------------------------------------------------ moving ----

/// Why a quarantine did not happen.
#[derive(Debug)]
enum QErr {
    /// No quarantine is possible here (another filesystem, no room for
    /// the folder, read-only): nothing was changed; a delete may follow.
    Unavailable(String),
    /// A safety check refused, or the move failed part way.
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for QErr {
    fn from(e: anyhow::Error) -> QErr {
        QErr::Failed(e)
    }
}

/// The checks `cleanup` makes before removing a file, then a rename of it
/// (through its parent's handle) into `to/tname`. With `expect`, the file
/// must still be the planned one.
fn move_file(
    path: &Path,
    expect: Option<&PlannedFile>,
    to: &OwnedFd,
    tname: &CStr,
    n: usize,
) -> Result<FileRec, QErr> {
    let (parent, name) = cleanup::split_parent(path)?;
    let dir = cleanup::open_dir_nofollow(&parent)?;
    let st =
        cleanup::fstatat_nofollow(&dir, &name).with_context(|| format!("{}", path.display()))?;
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(QErr::Failed(anyhow::anyhow!(
            "{} is no longer a regular file",
            path.display()
        )));
    }
    if let Some(f) = expect {
        f.matches(&st)?;
    }
    let open = cleanup::open_files();
    if !open
        .as_ref()
        .is_some_and(|s| !s.contains(&(st.st_dev, st.st_ino)))
    {
        return Err(QErr::Failed(anyhow::Error::new(crate::util::Refused(
            format!(
                "{} may be open (cannot scan /proc); skipped",
                path.display()
            ),
        ))));
    }
    let now =
        cleanup::fstatat_nofollow(&dir, &name).with_context(|| format!("{}", path.display()))?;
    if now.st_dev != st.st_dev || now.st_ino != st.st_ino {
        return Err(QErr::Failed(anyhow::Error::new(crate::util::Refused(
            format!("{} changed while planning; skipped", path.display()),
        ))));
    }
    if let Some(f) = expect {
        f.matches(&now)?;
    }
    rename_in(&dir, &name, to, tname, path)?;
    Ok(FileRec::from_stat(
        n,
        path,
        &now,
        now.st_blocks as u64 * 512,
    ))
}

/// Rename a checked folder (still the entry `ident` when given) into
/// `to/tname`, through its parent's handle.
fn move_dir(
    path: &Path,
    ident: Option<(u64, u64)>,
    size: u64,
    to: &OwnedFd,
    tname: &CStr,
    n: usize,
) -> Result<FileRec, QErr> {
    let (parent, name) = cleanup::split_parent(path)?;
    let dir = cleanup::open_dir_nofollow(&parent)?;
    let st =
        cleanup::fstatat_nofollow(&dir, &name).with_context(|| format!("{}", path.display()))?;
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(QErr::Failed(anyhow::anyhow!(
            "{} is no longer a real folder",
            path.display()
        )));
    }
    if let Some((dev, ino)) = ident {
        if st.st_dev != dev || st.st_ino != ino {
            return Err(QErr::Failed(anyhow::Error::new(crate::util::Refused(
                format!(
                    "{} is not the entry that was picked (replaced or moved); not deleted",
                    path.display()
                ),
            ))));
        }
    }
    rename_in(&dir, &name, to, tname, path)?;
    Ok(FileRec::from_stat(n, path, &st, size))
}

fn rename_in(
    dir: &OwnedFd,
    name: &CStr,
    to: &OwnedFd,
    tname: &CStr,
    shown: &Path,
) -> Result<(), QErr> {
    rename_noreplace(dir, name, to, tname).map_err(|e| match e.raw_os_error() {
        Some(libc::EXDEV) => QErr::Unavailable(format!(
            "{} is on another filesystem than its quarantine",
            shown.display()
        )),
        Some(libc::ENOSPC) | Some(libc::EROFS) | Some(libc::EDQUOT) => QErr::Unavailable(format!(
            "cannot move {} into quarantine: {e}",
            shown.display()
        )),
        _ => QErr::Failed(anyhow::anyhow!(
            "moving {} into quarantine: {e}",
            shown.display()
        )),
    })
}

/// The quarantine folder for an item's targets: all on one filesystem.
fn mount_of_item(item: &Item) -> Result<PathBuf, QErr> {
    let targets = cleanup::targets(item).unwrap_or_default();
    let first = targets
        .first()
        .ok_or_else(|| QErr::Unavailable("nothing to move".into()))?;
    let abs = cleanup::real_location(first).map_err(QErr::Failed)?;
    let Some(m) = mount_for(&abs) else {
        return Err(QErr::Unavailable(format!(
            "no quarantine for the filesystem of {}",
            first.display()
        )));
    };
    for t in &targets[1..] {
        let a = cleanup::real_location(t).map_err(QErr::Failed)?;
        if mount_for(&a).as_ref() != Some(&m) {
            return Err(QErr::Unavailable(
                "the files are on several filesystems".into(),
            ));
        }
    }
    Ok(m)
}

/// Move an item into quarantine, with the same checks and audit records as
/// `cleanup::apply`. Returns the entry id.
fn quarantine_item(item: &Item, rating: Safety) -> Result<String, QErr> {
    cleanup::allowed(item)?;
    if cleanup::kill_switch_active() {
        return Err(QErr::Failed(anyhow::Error::new(crate::util::Refused(
            format!("actions disabled by {}", cleanup::KILL_SWITCH),
        ))));
    }
    let mount = mount_of_item(item)?;
    let base = mount.join(DIR_NAME);
    let b = open_base(&mount, true).map_err(|e| QErr::Unavailable(format!("{e:#}")))?;
    let days = configured_days();
    let now = crate::util::now_secs();
    // Old entries go first: the quarantine never holds more than its days.
    let _ = expire_on(&mount, &base, days, now);
    let mut id = new_id(now, 0);
    let mut salt = 1;
    loop {
        match mkdirat(&b, &cstr(&id)) {
            Ok(()) => break,
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) && salt < 16 => {
                id = new_id(now, salt);
                salt += 1;
            }
            Err(e) => {
                return Err(QErr::Unavailable(format!(
                    "cannot create {}: {e}",
                    base.join(&id).display()
                )))
            }
        }
    }
    let d = openat_dir(&b, &cstr(&id)).map_err(|e| QErr::Unavailable(e.to_string()))?;
    let remove_empty = |b: &OwnedFd, id: &str| {
        let n = cstr(MANIFEST);
        // SAFETY: b is open; names are NUL-terminated.
        unsafe {
            libc::unlinkat(d.as_raw_fd(), n.as_ptr(), 0);
            libc::unlinkat(b.as_raw_fd(), cstr(id).as_ptr(), libc::AT_REMOVEDIR);
        }
    };
    let mut entry = Entry {
        id: id.clone(),
        base: base.clone(),
        mount: mount.clone(),
        t: now,
        title: item.what.clone(),
        rating: rating.label().into(),
        files: Vec::new(),
        size: 0,
        readable: true,
    };
    // The manifest is written before anything moves, so a crash part way
    // still leaves an entry that can be found and purged.
    if let Err(e) = write_at(&d, MANIFEST, entry.manifest().to_string().as_bytes()) {
        remove_empty(&b, &id);
        return Err(QErr::Unavailable(format!("{e:#}")));
    }
    let label = cleanup::action_audit_label(&item.action);
    let planned: u64 = match &item.action {
        Action::RemoveFiles { paths } => paths.len() as u64,
        _ => 1,
    };
    if let Err(e) = cleanup::try_audit(json!({
        "t": now,
        "phase": "intent",
        "level": item.level,
        "what": item.what,
        "action": label,
        "frees": item.frees,
        "planned": planned,
        "quarantine": id,
    })) {
        remove_empty(&b, &id);
        return Err(QErr::Failed(anyhow::Error::new(crate::util::Refused(
            format!("{e:#}; nothing was changed because the change could not be recorded"),
        ))));
    }
    let mut result: Result<(), QErr> = Ok(());
    let mut failed = 0u64;
    let name = |n: usize| cstr(&n.to_string());
    match &item.action {
        Action::Remove { path } => match move_file(path, None, &d, &name(0), 0) {
            Ok(r) => entry.files.push(r),
            Err(e) => result = Err(e),
        },
        Action::RemoveFiles { paths } => {
            for (n, f) in paths.iter().enumerate() {
                if cleanup::kill_switch_active() {
                    result = Err(QErr::Failed(anyhow::Error::new(crate::util::Refused(
                        format!(
                            "actions disabled by {} during selective batch",
                            cleanup::KILL_SWITCH
                        ),
                    ))));
                    break;
                }
                match move_file(&f.path, Some(f), &d, &name(n), n) {
                    Ok(r) => entry.files.push(r),
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
        }
        Action::RemoveTree { path } => {
            result = cleanup::remove_tree_opts(path, true)
                .map_err(QErr::Failed)
                .and_then(|()| {
                    let size = if item.frees > 0 {
                        item.frees
                    } else {
                        cleanup::dir_bytes_pub(path)
                    };
                    move_dir(path, None, size, &d, &name(0), 0)
                })
                .map(|r| entry.files.push(r));
        }
        Action::RemovePicked { path, dev, ino } => {
            result = (|| -> Result<(), QErr> {
                if cleanup::check_picked(path, *dev, *ino)? {
                    if let Some(f) = cleanup::open_file_under(path)? {
                        return Err(QErr::Failed(anyhow::Error::new(crate::util::Refused(
                            format!(
                                "{} is open in a process; {} not deleted",
                                f.display(),
                                path.display()
                            ),
                        ))));
                    }
                    let size = if item.frees > 0 {
                        item.frees
                    } else {
                        cleanup::dir_bytes_pub(path)
                    };
                    entry
                        .files
                        .push(move_dir(path, Some((*dev, *ino)), size, &d, &name(0), 0)?);
                } else {
                    let m = std::fs::symlink_metadata(path).map_err(anyhow::Error::from)?;
                    use std::os::unix::fs::MetadataExt;
                    let f = PlannedFile {
                        path: path.clone(),
                        dev: *dev,
                        ino: *ino,
                        mtime: m.mtime(),
                        size: m.len(),
                        single_link: false,
                    };
                    entry
                        .files
                        .push(move_file(path, Some(&f), &d, &name(0), 0)?);
                }
                Ok(())
            })();
        }
        Action::RemoveDuplicate { path, dup } => {
            result = (|| -> Result<(), QErr> {
                // The copy that stays is checked again first (SAFE-5).
                crate::dupes::verify(path, dup).map_err(QErr::Failed)?;
                match &**dup {
                    crate::dupes::Removal::File { file, .. } => {
                        entry
                            .files
                            .push(move_file(path, Some(file), &d, &name(0), 0)?);
                        Ok(())
                    }
                    crate::dupes::Removal::Tag { .. } => Err(QErr::Unavailable(
                        "untagging an image is never quarantined".into(),
                    )),
                }
            })();
        }
        Action::Run { .. } | Action::TailAndTruncate { .. } | Action::Log(_) => {
            result = Err(QErr::Unavailable("this action is never quarantined".into()));
        }
    }
    if result.is_err() {
        failed = 1;
    }
    let completed = entry.files.len() as u64;
    entry.size = entry.files.iter().map(|f| f.size).sum();
    if completed == 0 {
        remove_empty(&b, &id);
    } else if let Err(e) = write_at(&d, MANIFEST, entry.manifest().to_string().as_bytes()) {
        tracing::warn!("quarantine manifest {id} not rewritten: {e:#}");
    }
    // Nothing moved and nothing changed: say so in the record, so the
    // History does not show a failure where a delete follows.
    let fallback = matches!(&result, Err(QErr::Unavailable(_))) && completed == 0;
    let err_text = match &result {
        Err(QErr::Unavailable(s)) => Some(s.clone()),
        Err(QErr::Failed(e)) => Some(format!("{e:#}")),
        Ok(()) => None,
    };
    let recorded = cleanup::try_audit(json!({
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
        "error": err_text,
        "quarantine": if completed > 0 { Some(id.clone()) } else { None },
        "quarantine_unavailable": fallback,
        "kept_days": days,
    }));
    match (result, recorded) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(a)) => Err(QErr::Failed(
            a.context("the change was made but its audit record could not be written"),
        )),
        (Ok(()), Ok(())) => Ok(id),
    }
}

// -------------------------------------------------------------- apply ----

/// What to do when an item cannot be quarantined.
pub enum Fallback<'a> {
    /// Change nothing and say why (the TUI: the user may then delete
    /// permanently with p).
    Refuse,
    /// Tell the user through this, then delete (the CLI).
    Warn(&'a mut dyn FnMut(&str)),
    /// Delete and only log it (automatic cleanup).
    Log,
}

pub struct Opts<'a> {
    pub rating: Safety,
    /// Delete now even when the rule says quarantine (`--no-quarantine`,
    /// `p` in the TUI).
    pub no_quarantine: bool,
    pub fallback: Fallback<'a>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Done {
    /// Deleted (or run) as before.
    Deleted,
    /// Moved into quarantine under this id.
    Quarantined(String),
    /// Could not be quarantined (why); deleted instead.
    FellBack(String),
}

/// Apply one item by the quarantine rule: quarantined, or deleted as
/// `cleanup::apply` does.
pub fn apply(item: &Item, o: &mut Opts) -> Result<Done> {
    if o.no_quarantine || disposal(o.rating, &item.action) == Disposal::Delete {
        return cleanup::apply(item).map(|()| Done::Deleted);
    }
    match quarantine_item(item, o.rating) {
        Ok(id) => Ok(Done::Quarantined(id)),
        Err(QErr::Failed(e)) => Err(e),
        Err(QErr::Unavailable(why)) => match &mut o.fallback {
            Fallback::Refuse => Err(anyhow::Error::new(crate::util::Refused(format!(
                "could not quarantine: {why}; nothing deleted (p in the confirmation deletes permanently)"
            )))),
            Fallback::Warn(f) => {
                f(&format!(
                    "warning: could not quarantine {}: {why}; deleting it permanently instead",
                    item.what
                ));
                cleanup::apply(item).map(|()| Done::FellBack(why))
            }
            Fallback::Log => {
                tracing::warn!(what = %item.what, "quarantine unavailable ({why}); deleted instead");
                cleanup::audit(json!({
                    "t": crate::util::now_secs(),
                    "what": item.what,
                    "quarantine_fallback": why,
                }));
                cleanup::apply(item).map(|()| Done::FellBack(why))
            }
        },
    }
}

/// Automatic cleanup's apply: the same rule, falling back silently (logged).
pub fn apply_auto(item: &Item) -> Result<()> {
    apply(
        item,
        &mut Opts {
            rating: default_rating(item),
            no_quarantine: false,
            fallback: Fallback::Log,
        },
    )
    .map(|_| ())
}

/// The filesystem holding `p` (or its nearest existing parent) at or above
/// the critical level: (that folder, used %).
fn critical_at(p: &Path, crit: f64) -> Option<(String, f64)> {
    let mut q = p;
    while std::fs::symlink_metadata(q).is_err() {
        q = q.parent()?;
    }
    let s = q.to_string_lossy().into_owned();
    let u = crate::sentinel::statvfs(&s).ok()?;
    let pct = u.used_pct();
    (pct >= crit).then(|| {
        (
            mount_for(q)
                .map(|m| m.to_string_lossy().into_owned())
                .unwrap_or(s),
            pct,
        )
    })
}

/// The warning for a quarantine on a critical filesystem holding `p`.
pub fn critical_warning(p: &Path, delete_now: &str) -> Option<String> {
    let (m, pct) = critical_at(p, critical_pct())?;
    Some(format!(
        "{m} is {pct:.0}% full: quarantine frees nothing there until it is purged. {delete_now} deletes permanently now."
    ))
}

/// What a confirmation says about quarantine for these items (rated):
/// how many are quarantined and deleted, and the critical disks where a
/// quarantine frees nothing until purged.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Note {
    pub quarantined: usize,
    pub deleted: usize,
    pub days: u64,
    /// (mount, used %) at or above the critical level.
    pub critical: Vec<(String, f64)>,
}

pub fn note(items: &[(Item, Safety)], no_quarantine: bool) -> Note {
    let crit = critical_pct();
    let mps = mount_points();
    let mut checked = std::collections::HashSet::new();
    let mut n = Note {
        days: configured_days(),
        ..Note::default()
    };
    for (i, s) in items {
        if no_quarantine || disposal(*s, &i.action) == Disposal::Delete {
            n.deleted += 1;
            continue;
        }
        n.quarantined += 1;
        if let Some(t) = cleanup::targets(i).and_then(|t| t.first().cloned()) {
            // One usage check per disk, not per item.
            let key = mps
                .iter()
                .find(|m| t.starts_with(m))
                .cloned()
                .unwrap_or_else(|| t.parent().unwrap_or(&t).to_path_buf());
            if !checked.insert(key) {
                continue;
            }
            if let Some(c) = critical_at(&t, crit) {
                if !n.critical.iter().any(|x| x.0 == c.0) {
                    n.critical.push(c);
                }
            }
        }
    }
    n
}

impl Note {
    /// The lines a confirmation shows (plain sentences). `delete_now`
    /// names how to delete permanently there.
    pub fn lines(&self, delete_now: &str) -> Vec<String> {
        let mut v = Vec::new();
        if self.quarantined > 0 {
            v.push(format!(
                "{} item{} will be moved to quarantine and kept {} days (dux undo, or u in History, restores).",
                self.quarantined,
                if self.quarantined == 1 { "" } else { "s" },
                self.days
            ));
        }
        if self.deleted > 0 && self.quarantined > 0 {
            v.push(format!(
                "{} item{} will be deleted at once.",
                self.deleted,
                if self.deleted == 1 { "" } else { "s" }
            ));
        }
        for (m, pct) in &self.critical {
            v.push(format!(
                "{m} is {pct:.0}% full: quarantine frees nothing there until it is purged. {delete_now} deletes permanently now."
            ));
        }
        v
    }
}

// ----------------------------------------------------- restore, purge ----

fn need_root() -> Result<()> {
    crate::refuse_unless!(
        euid() == 0,
        "the quarantine belongs to root: run this as root"
    );
    Ok(())
}

/// Put an entry back where it came from. Refuses (changing nothing) when
/// any original path exists again, its folder is gone, or it is now
/// never-touch; never overwrites.
pub fn restore(e: &Entry) -> Result<usize> {
    anyhow::ensure!(
        e.readable,
        "{} has no readable manifest; it cannot be restored, only purged",
        e.id
    );
    let b = open_base(&e.mount, false)?;
    let d = openat_dir(&b, &cstr(&e.id))
        .with_context(|| format!("{}", e.base.join(&e.id).display()))?;
    let qdev = fstat(&d)?.st_dev;
    // Every check first: a restore is all or nothing at the start.
    let mut plan: Vec<(&FileRec, OwnedFd, CString)> = Vec::new();
    for f in &e.files {
        let p = &f.path;
        anyhow::ensure!(p.is_absolute(), "{} is not an absolute path", p.display());
        crate::refuse_unless!(
            !p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
            "{} contains ..; not restored",
            p.display()
        );
        crate::refuse_unless!(
            !inside(p),
            "{} is inside a quarantine; not restored",
            p.display()
        );
        crate::refuse_unless!(
            !cleanup::system_path(&p.to_string_lossy()),
            "{} is a system or top-level path; not restored",
            p.display()
        );
        crate::protect::check(p)?;
        let (parent, name) = cleanup::split_parent(p)?;
        let pfd = cleanup::open_dir_nofollow(&parent).map_err(|_| {
            anyhow::Error::new(crate::util::Refused(format!(
                "the folder {} is gone (or is reached through a symlink); {} not restored. Create the folder, then run dux undo {} again",
                parent.display(),
                p.display(),
                e.id
            )))
        })?;
        crate::refuse_unless!(
            cleanup::fstatat_nofollow(&pfd, &name).is_err(),
            "{} exists again; not restored (dux never overwrites). Move it away, then run dux undo {} again",
            p.display(),
            e.id
        );
        crate::refuse_unless!(
            fstat(&pfd)?.st_dev == qdev,
            "{} is now on another filesystem than the quarantine; not restored",
            parent.display()
        );
        let held = cleanup::fstatat_nofollow(&d, &cstr(&f.n.to_string()))
            .with_context(|| format!("the quarantined copy of {} is missing", p.display()))?;
        let is_dir = held.st_mode & libc::S_IFMT == libc::S_IFDIR;
        crate::refuse_unless!(
            held.st_ino == f.ino && is_dir == f.dir,
            "the quarantined copy of {} is not what was moved; not restored",
            p.display()
        );
        plan.push((f, pfd, name));
    }
    cleanup::try_audit(json!({
        "t": crate::util::now_secs(),
        "phase": "intent",
        "what": format!("restore {}", e.title),
        "action": "restore",
        "quarantine": e.id,
        "planned": plan.len(),
    }))
    .map_err(|err| {
        anyhow::Error::new(crate::util::Refused(format!(
            "{err:#}; nothing was restored because it could not be recorded"
        )))
    })?;
    let mut restored: Vec<usize> = Vec::new();
    let mut result = Ok(());
    for (f, pfd, name) in &plan {
        let held = cstr(&f.n.to_string());
        if let Err(err) = rename_noreplace(&d, &held, pfd, name) {
            result = Err(anyhow::anyhow!("restoring {}: {err}", f.path.display()));
            break;
        }
        restored.push(f.n);
        put_back_meta(pfd, name, f);
    }
    let left: Vec<FileRec> = e
        .files
        .iter()
        .filter(|f| !restored.contains(&f.n))
        .cloned()
        .collect();
    if left.is_empty() {
        // SAFETY: d and b are open; names are NUL-terminated.
        unsafe {
            libc::unlinkat(d.as_raw_fd(), cstr(MANIFEST).as_ptr(), 0);
            libc::unlinkat(b.as_raw_fd(), cstr(&e.id).as_ptr(), libc::AT_REMOVEDIR);
        }
    } else if !restored.is_empty() {
        let mut rest = e.clone();
        rest.size = left.iter().map(|f| f.size).sum();
        rest.files = left;
        let _ = write_at(&d, MANIFEST, rest.manifest().to_string().as_bytes());
    }
    let recorded = cleanup::try_audit(json!({
        "t": crate::util::now_secs(),
        "phase": "result",
        "what": format!("restore {}", e.title),
        "action": "restore",
        "quarantine": e.id,
        "frees": 0,
        "ok": result.is_ok(),
        "completed": restored.len(),
        "failed": u64::from(result.is_err()),
        "error": result.as_ref().err().map(|x: &anyhow::Error| format!("{x:#}")),
    }));
    result?;
    recorded.context("restored, but the audit record could not be written")?;
    Ok(restored.len())
}

/// Owner, mode and mtime as recorded, when the restored entry differs.
fn put_back_meta(pfd: &OwnedFd, name: &CStr, f: &FileRec) {
    let Ok(st) = cleanup::fstatat_nofollow(pfd, name) else {
        return;
    };
    if st.st_ino != f.ino {
        return;
    }
    // SAFETY: pfd is open; name is NUL-terminated; no symlink is followed
    // (the entry was just checked to be the restored file or folder).
    unsafe {
        if st.st_uid != f.uid || st.st_gid != f.gid {
            libc::fchownat(
                pfd.as_raw_fd(),
                name.as_ptr(),
                f.uid,
                f.gid,
                libc::AT_SYMLINK_NOFOLLOW,
            );
        }
        if st.st_mode & 0o7777 != f.mode {
            libc::fchmodat(pfd.as_raw_fd(), name.as_ptr(), f.mode as libc::mode_t, 0);
        }
        if st.st_mtime != f.mtime || st.st_mtime_nsec != f.mtime_nsec {
            let ts = [
                libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_OMIT,
                },
                libc::timespec {
                    tv_sec: f.mtime as libc::time_t,
                    tv_nsec: f.mtime_nsec as _,
                },
            ];
            libc::utimensat(
                pfd.as_raw_fd(),
                name.as_ptr(),
                ts.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            );
        }
    }
}

/// Delete an entry for real. Obeys `dux actions off`; audited.
pub fn purge(e: &Entry) -> Result<u64> {
    crate::refuse_unless!(
        !cleanup::kill_switch_active(),
        "actions disabled by {}",
        cleanup::KILL_SWITCH
    );
    // The base must still be dux's own folder.
    open_base(&e.mount, false)?;
    let what = format!("purge quarantine {} ({})", e.id, e.title);
    cleanup::try_audit(json!({
        "t": crate::util::now_secs(),
        "phase": "intent",
        "what": what,
        "action": "purge",
        "quarantine": e.id,
        "frees": e.size,
    }))
    .map_err(|err| {
        anyhow::Error::new(crate::util::Refused(format!(
            "{err:#}; nothing was purged because it could not be recorded"
        )))
    })?;
    let r = cleanup::remove_dir_same_fs(&e.base.join(&e.id));
    let recorded = cleanup::try_audit(json!({
        "t": crate::util::now_secs(),
        "phase": "result",
        "what": what,
        "action": "purge",
        "quarantine": e.id,
        "frees": e.size,
        "ok": r.is_ok(),
        "completed": u64::from(r.is_ok()),
        "failed": u64::from(r.is_err()),
        "error": r.as_ref().err().map(|x| format!("{x:#}")),
    }));
    r?;
    recorded.context("purged, but the audit record could not be written")?;
    Ok(e.size)
}

/// Purge the entries of one quarantine folder older than `days`.
fn expire_on(mount: &Path, base: &Path, days: u64, now: i64) -> Vec<(String, Result<u64>)> {
    if cleanup::kill_switch_active() {
        return Vec::new();
    }
    entries_in(mount, base)
        .into_iter()
        .filter(|e| now - e.t >= days as i64 * 86_400)
        .map(|e| (e.id.clone(), purge(&e)))
        .collect()
}

/// Purge everything older than the retention, everywhere (the sentinel,
/// hourly). Returns (entries purged, bytes).
pub fn expire(days: u64, now: i64) -> (usize, u64) {
    let mut out = (0, 0);
    for (m, b) in bases() {
        // Read-only here (the sentinel's sandbox without the folder
        // allowed): the next quarantine on that disk, or dux undo --purge,
        // expires it instead.
        if crate::sentinel::statvfs(&b.to_string_lossy()).is_ok_and(|u| u.readonly) {
            continue;
        }
        for (id, r) in expire_on(&m, &b, days, now) {
            match r {
                Ok(n) => {
                    out.0 += 1;
                    out.1 += n;
                }
                Err(e) => tracing::warn!("quarantine {id} not purged: {e:#}"),
            }
        }
    }
    out
}

/// The sentinel's hourly expiry, off its main loop. Never in a one-shot
/// check or a dry run.
pub fn sentinel_tick(once: bool, dry_run: bool) {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    if once || dry_run {
        return;
    }
    {
        let mut l = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if l.is_some_and(|t| t.elapsed() < Duration::from_secs(3600)) {
            return;
        }
        *l = Some(Instant::now());
    }
    let _ = crate::util::spawn_named("dux-quarantine", || {
        let (n, b) = expire(configured_days(), crate::util::now_secs());
        if n > 0 {
            tracing::info!(entries = n, bytes = b, "expired quarantine purged");
        }
    });
}

/// Automatic cleanup, before anything else: purge the oldest entries on the
/// filesystem of `mount` while it is at or above `start_pct`.
pub fn purge_for_space(
    mount: &str,
    start_pct: f64,
    used: &mut dyn FnMut() -> Option<(f64, u64)>,
) -> Vec<(String, u64)> {
    use std::os::unix::fs::MetadataExt;
    let mut done = Vec::new();
    let Ok(dev) = std::fs::metadata(mount).map(|m| m.dev()) else {
        return done;
    };
    let mut v: Vec<Entry> = list()
        .into_iter()
        .filter(|e| std::fs::metadata(&e.base).is_ok_and(|m| m.dev() == dev))
        .collect();
    v.sort_by_key(|e| e.t);
    for e in v {
        if used().is_none_or(|(pct, _)| pct < start_pct) {
            break;
        }
        match purge(&e) {
            Ok(n) => done.push((format!("purge quarantine {} ({})", e.id, e.title), n)),
            Err(err) => tracing::warn!("quarantine {} not purged: {err:#}", e.id),
        }
    }
    done
}

// ---------------------------------------------------------------- CLI ----

/// `dux undo`: list; `dux undo ID`: restore; `dux undo --purge ...`.
pub fn cli(
    id: Option<String>,
    purge_it: bool,
    all: bool,
    older_than: Option<u64>,
    json_out: bool,
) -> Result<()> {
    let now = crate::util::now_secs();
    let days = configured_days();
    if purge_it {
        let picked =
            usize::from(id.is_some()) + usize::from(all) + usize::from(older_than.is_some());
        anyhow::ensure!(
            picked == 1,
            "dux undo --purge needs one of: an ID, --all, or --older-than DAYS"
        );
        need_root()?;
        let targets: Vec<Entry> = match (&id, older_than) {
            (Some(id), _) => vec![find(id)?],
            (None, Some(d)) => list()
                .into_iter()
                .filter(|e| now - e.t >= d as i64 * 86_400)
                .collect(),
            (None, None) => list(),
        };
        if targets.is_empty() {
            println!("Nothing to purge.");
            return Ok(());
        }
        let (mut n, mut bytes, mut err) = (0usize, 0u64, None);
        for e in &targets {
            match purge(e) {
                Ok(b) => {
                    n += 1;
                    bytes += b;
                    println!(
                        "purged  {:>10}  {}  {}",
                        human(b as i64),
                        e.id,
                        e.origin_text()
                    );
                }
                Err(x) => {
                    println!("skipped {:>10}  {}: {x:#}", human(e.size as i64), e.id);
                    err.get_or_insert(x);
                }
            }
        }
        println!(
            "Purged {n} of {}, {} freed.",
            targets.len(),
            human(bytes as i64)
        );
        return match err {
            Some(e) => Err(e),
            None => Ok(()),
        };
    }
    anyhow::ensure!(
        !all && older_than.is_none(),
        "--all and --older-than go with --purge"
    );
    if let Some(id) = id {
        need_root()?;
        let e = find(&id)?;
        let n = restore(&e)?;
        println!(
            "Restored {} ({} item{}, {}): {}",
            e.id,
            n,
            if n == 1 { "" } else { "s" },
            human(e.size as i64),
            e.origin_text()
        );
        return Ok(());
    }
    let v = list();
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": "dux.undo/1",
                "kept_days": days,
                "entries": v.iter().map(|e| e.json(now, days)).collect::<Vec<_>>(),
            }))?
        );
        return Ok(());
    }
    if v.is_empty() {
        println!("Nothing in quarantine.");
        return Ok(());
    }
    println!(
        "{:<20}  {:>10}  {:>4}  {:<7}  FROM",
        "ID", "SIZE", "AGE", "RATING"
    );
    for e in &v {
        println!(
            "{:<20}  {:>10}  {:>4}  {:<7}  {}",
            e.id,
            human(e.size as i64),
            crate::insight::age_text(e.t, now),
            if e.rating.is_empty() { "-" } else { &e.rating },
            e.origin_text()
        );
    }
    let total: u64 = v.iter().map(|e| e.size).sum();
    println!(
        "{} in {} entr{}, kept {days} days. dux undo ID restores; dux undo --purge ID deletes for good.",
        human(total as i64),
        v.len(),
        if v.len() == 1 { "y" } else { "ies" }
    );
    Ok(())
}

#[cfg(test)]
mod tests;
