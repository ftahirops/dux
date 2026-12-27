//! Compress rotated logs (`dux logs`, `dux fix`, Cleanup, the Logs view `z`
//! key and automatic cleanup): rotated copies that logrotate left
//! uncompressed, older than a day, open in no process, are gzipped next to
//! themselves and the original removed.
//!
//! The system `gzip -9` does the work (always present where logrotate is;
//! no compression library in the binary). It writes to a new hidden file in
//! the same folder, which is synced, given the original's owner, mode and
//! times, checked (gzip -t and the stored length), and linked to
//! `<name>.gz` without replacing anything. The original is removed only
//! while it is still the very file that was planned (device, inode, mtime,
//! size) and no process has it open.

use crate::cleanup::{Action, Item, PlannedFile, Provenance};
use crate::insight::LogFile;
use crate::logrotate::Config;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Rotated copies younger than this are left alone.
pub const MIN_AGE: i64 = 86_400;
/// Smaller copies are not worth a process.
pub const MIN_BYTES: u64 = 64 << 10;
/// What gzip usually saves on a text log, for estimates ("about").
pub const RATIO_PCT: u64 = 90;

const COMPRESSED: &[&str] = &[
    ".gz", ".xz", ".zst", ".bz2", ".lz4", ".lzma", ".lz", ".z", ".zip", ".7z", ".br",
];

/// A rotated log to compress.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub path: PathBuf,
    pub bytes: u64,
    /// Space it takes on disk.
    pub disk: u64,
    pub mtime: i64,
    pub dev: u64,
    pub ino: u64,
}

impl Candidate {
    /// About what compressing frees.
    pub fn frees(&self) -> u64 {
        self.disk / 100 * RATIO_PCT
    }

    pub fn planned(&self) -> PlannedFile {
        PlannedFile {
            path: self.path.clone(),
            dev: self.dev,
            ino: self.ino,
            mtime: self.mtime,
            size: self.bytes,
            single_link: true,
        }
    }
}

/// Is the date-like tail of a name ("2026-01-01", "20260101",
/// "2026-01-01-1700") a rotation stamp?
fn stamp(s: &str) -> bool {
    let digits = s.chars().filter(char::is_ascii_digit).count();
    (s.starts_with("19") || s.starts_with("20"))
        && s.get(..4)
            .is_some_and(|y| y.chars().all(|c| c.is_ascii_digit()))
        && digits >= 8
        && s.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | '_' | '.' | 'T' | ':'))
}

/// The active log's name for a rotated, uncompressed copy: "app.log.1",
/// "syslog.2", "dpkg.log-20261120", "app.log.2026-01-01" -> Some(base);
/// compressed copies, active logs, data files and dux's own files -> None.
pub fn rotated_uncompressed(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if name.starts_with('.')
        || COMPRESSED.iter().any(|e| lower.ends_with(e))
        || name.ends_with(".dux-tail")
        || crate::cleanup::is_data_file(name)
    {
        return None;
    }
    let base = crate::cleanup::rotated_base(name).or_else(|| {
        name.char_indices()
            .find(|&(i, c)| i > 0 && matches!(c, '.' | '-' | '_') && stamp(&name[i + 1..]))
            .map(|(i, _)| name[..i].to_string())
    })?;
    // A rotated database or archive ("db.sqlite.1") is data, not a log.
    (!crate::cleanup::is_data_file(&base)).then_some(base)
}

/// Does the start of the file look like text (no NUL byte)?
fn looks_text(f: &mut std::fs::File) -> bool {
    use std::io::Read;
    let mut b = Vec::new();
    Read::take(f, 8192).read_to_end(&mut b).is_ok() && !b.contains(&0)
}

/// Rotated, uncompressed logs worth compressing under `scan_root`: in
/// /var/log, beside the logs found, and in the folders logrotate rules
/// name. `open`: files a process has open now.
pub fn candidates(
    cfg: &Config,
    scan_root: &Path,
    logs: &[LogFile],
    open: &HashSet<(u64, u64)>,
    now: i64,
) -> Vec<Candidate> {
    let mut dirs: Vec<(PathBuf, usize)> = vec![(PathBuf::from("/var/log"), 6)];
    for l in logs {
        if let Some(d) = Path::new(&l.path).parent() {
            dirs.push((d.to_path_buf(), 0));
        }
    }
    for r in &cfg.rules {
        for p in &r.patterns {
            let lit: PathBuf = Path::new(p)
                .components()
                .take_while(|c| !c.as_os_str().to_string_lossy().contains(['*', '?', '[']))
                .collect();
            // The folder holding the log (or the literal part of a glob).
            let d = if lit.as_os_str().len() == p.len() {
                lit.parent().map(Path::to_path_buf)
            } else {
                Some(lit)
            };
            if let Some(d) = d.filter(|d| d.components().count() > 2) {
                dirs.push((d, 0));
            }
        }
    }
    let root = scan_root.to_string_lossy();
    let under_root = |host: &Path| {
        let h = host.to_string_lossy();
        root == "/" || h == root || h.starts_with(&format!("{}/", root.trim_end_matches('/')))
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (host_dir, depth) in dirs {
        if host_dir.to_string_lossy().contains("/docker/containers") {
            continue;
        }
        for (p, m) in crate::cleanup::files_under_pub(&cfg.real(&host_dir), depth) {
            if !seen.insert(p.clone()) {
                continue;
            }
            let host = cfg.host(&p);
            if let Some(c) = candidate(&p, &host, &m, open, now) {
                if under_root(&host) {
                    out.push(c);
                }
            }
        }
    }
    drop_delayed(cfg, &mut out);
    out.sort_by_key(|c| std::cmp::Reverse(c.disk));
    out
}

/// Every check a file must pass to be offered (and, mostly, again when it
/// is compressed). `real` is where it is, `host` the path rules name.
fn candidate(
    real: &Path,
    host: &Path,
    m: &std::fs::Metadata,
    open: &HashSet<(u64, u64)>,
    now: i64,
) -> Option<Candidate> {
    let name = real.file_name()?.to_string_lossy().into_owned();
    rotated_uncompressed(&name)?;
    let rel = host.strip_prefix("/var/log").unwrap_or(host);
    let dir = host.parent()?.to_string_lossy().into_owned();
    if !m.is_file()
        || m.nlink() != 1
        || m.len() < MIN_BYTES
        || now - m.mtime() < MIN_AGE
        || open.contains(&(m.dev(), m.ino()))
        || crate::cleanup::is_protected(rel)
        || crate::cleanup::is_binary_log(host)
        || !(host.starts_with("/var/log")
            || crate::insight::is_log(dir.as_bytes(), name.as_bytes()))
        || std::fs::symlink_metadata(gz_path(real)).is_ok()
    {
        return None;
    }
    let mut f = std::fs::File::open(real).ok()?;
    if !looks_text(&mut f) {
        return None;
    }
    Some(Candidate {
        path: real.to_path_buf(),
        bytes: m.len(),
        disk: m.blocks() * 512,
        mtime: m.mtime(),
        dev: m.dev(),
        ino: m.ino(),
    })
}

/// A rule with `compress` and `delaycompress` compresses its newest rotated
/// copy on its next run: that one is left to logrotate.
fn drop_delayed(cfg: &Config, out: &mut Vec<Candidate>) {
    let mut newest: HashMap<PathBuf, (i64, PathBuf)> = HashMap::new();
    for c in out.iter() {
        let Some(name) = c.path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let Some(base) = rotated_uncompressed(&name) else {
            continue;
        };
        let active = cfg.host(&c.path.with_file_name(base));
        let delayed = cfg
            .rule_for(&active.to_string_lossy())
            .is_some_and(|r| r.opts.compress && r.opts.delaycompress);
        if delayed {
            let e = newest.entry(active).or_insert((c.mtime, c.path.clone()));
            if c.mtime > e.0 {
                *e = (c.mtime, c.path.clone());
            }
        }
    }
    let skip: HashSet<PathBuf> = newest.into_values().map(|(_, p)| p).collect();
    out.retain(|c| !skip.contains(&c.path));
}

/// Rotated logs to compress in one folder (automatic cleanup's approved
/// folders), with the host's logrotate rules.
pub fn plan_dir(dir: &Path, open: &HashSet<(u64, u64)>, now: i64) -> Vec<Item> {
    let cfg = Config::load(Path::new("/"));
    let mut out = Vec::new();
    for (p, m) in crate::cleanup::files_under_pub(dir, 6) {
        if let Some(c) = candidate(&p, &p, &m, open, now) {
            out.push(c);
        }
    }
    drop_delayed(&cfg, &mut out);
    out.iter().map(item).collect()
}

pub fn gz_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(".gz");
    PathBuf::from(s)
}

pub fn item(c: &Candidate) -> Item {
    Item {
        level: 2,
        what: format!(
            "compress rotated log {} ({}, about {} freed)",
            c.path.display(),
            crate::util::human(c.bytes as i64),
            crate::util::human(c.frees() as i64)
        ),
        action: Action::Log(crate::logops::LogOp::Compress { file: c.planned() }),
        frees: c.frees(),
        provenance: Provenance::CompressRotated,
    }
}

pub fn suggestion(c: &Candidate) -> crate::fix::Suggestion {
    crate::fix::assess(item(c))
}

/// The compress action for one log picked in the Logs view, checked now.
pub fn item_for_path(path: &str, now: i64) -> Result<Item, String> {
    let p = Path::new(path);
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if rotated_uncompressed(&name).is_none() {
        return Err(format!("{name} is not an uncompressed rotated log"));
    }
    let m = std::fs::symlink_metadata(p).map_err(|e| format!("{path}: {e}"))?;
    let open = crate::cleanup::open_now();
    candidate(p, p, &m, &open, now)
        .map(|c| item(&c))
        .ok_or_else(|| {
            format!(
                "{name} cannot be compressed: open, protected, under {}, younger than a day, hard-linked, binary, or its .gz exists",
                crate::util::human(MIN_BYTES as i64)
            )
        })
}

/// Removes a file of ours (the temp file) when dropped, unless disarmed.
struct TempGuard<'a> {
    dir: &'a std::os::fd::OwnedFd,
    name: &'a std::ffi::CStr,
    armed: bool,
}

impl Drop for TempGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            use std::os::fd::AsRawFd;
            // SAFETY: dir is open; name is NUL-terminated.
            unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), 0) };
        }
    }
}

/// Wait for a child, killing it after `limit`.
fn wait_for(
    child: &mut std::process::Child,
    limit: std::time::Duration,
) -> Result<std::process::ExitStatus> {
    let start = std::time::Instant::now();
    loop {
        if let Some(st) = child.try_wait()? {
            return Ok(st);
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!(
                "gzip took longer than {} minutes; stopped",
                limit.as_secs() / 60
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The checks a compress makes before it starts, for a dry run as well.
pub fn check(f: &PlannedFile) -> Result<String> {
    let name = f
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::refuse_unless!(
        rotated_uncompressed(&name).is_some(),
        "{} is not an uncompressed rotated log",
        f.path.display()
    );
    crate::refuse_unless!(
        !crate::cleanup::is_protected(f.path.strip_prefix("/var/log").unwrap_or(&f.path))
            && !crate::cleanup::is_binary_log(&f.path),
        "{} is a protected or binary log",
        f.path.display()
    );
    let (parent, cname) = crate::cleanup::split_parent(&f.path)?;
    let dir = crate::cleanup::open_dir_nofollow(&parent)?;
    let st = crate::cleanup::fstatat_nofollow(&dir, &cname)
        .with_context(|| format!("{}", f.path.display()))?;
    anyhow::ensure!(
        st.st_mode & libc::S_IFMT == libc::S_IFREG,
        "{} is not a regular file",
        f.path.display()
    );
    f.matches(&st)?;
    let gz = std::ffi::CString::new(format!("{name}.gz"))?;
    crate::refuse_unless!(
        crate::cleanup::fstatat_nofollow(&dir, &gz).is_err(),
        "{}.gz already exists; nothing is replaced",
        f.path.display()
    );
    let open = crate::cleanup::open_files();
    crate::refuse_unless!(
        open.as_ref()
            .is_some_and(|s| !s.contains(&(st.st_dev, st.st_ino))),
        "{} is open in a process (or /proc cannot be scanned); skipped",
        f.path.display()
    );
    anyhow::ensure!(
        crate::util::which("gzip").is_some(),
        "gzip is not installed here"
    );
    Ok(format!(
        "would compress {} ({}) to {}.gz",
        f.path.display(),
        crate::util::human(st.st_size),
        name
    ))
}

/// gzip -9 one rotated log next to itself, then remove the original (see
/// the module comment for every check).
pub fn compress(f: &PlannedFile) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::fd::{AsRawFd, FromRawFd};
    check(f)?;
    let (parent, name) = crate::cleanup::split_parent(&f.path)?;
    let dir = crate::cleanup::open_dir_nofollow(&parent)?;
    let base = name.to_string_lossy().into_owned();
    let gz = std::ffi::CString::new(format!("{base}.gz"))?;
    let tmp = std::ffi::CString::new(format!(".{base}.dux-gz"))?;
    // The original, read through its folder's handle and never a link.
    // SAFETY: dir is open; name is NUL-terminated; the fd is owned below.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    anyhow::ensure!(
        fd >= 0,
        "opening {}: {}",
        f.path.display(),
        std::io::Error::last_os_error()
    );
    // SAFETY: fd was just opened and is owned by nothing else.
    let mut src = unsafe { std::fs::File::from_raw_fd(fd) };
    let m = src.metadata()?;
    crate::refuse_unless!(
        m.dev() == f.dev && m.ino() == f.ino && m.mtime() == f.mtime && m.len() == f.size,
        "{} is not the file that was planned (replaced or changed); skipped",
        f.path.display()
    );
    crate::refuse_unless!(
        m.nlink() == 1,
        "{} has {} hard links; skipped",
        f.path.display(),
        m.nlink()
    );
    crate::refuse_unless!(
        looks_text(&mut src),
        "{} holds binary data; not compressed",
        f.path.display()
    );
    src.seek(SeekFrom::Start(0))?;
    // A temp file left by an interrupted run of ours is replaced.
    // SAFETY: dir is open; tmp is NUL-terminated.
    unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
    // SAFETY: as above; O_EXCL makes it a new file.
    let tfd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    anyhow::ensure!(
        tfd >= 0,
        "creating a temp file in {}: {}",
        parent.display(),
        std::io::Error::last_os_error()
    );
    // SAFETY: tfd was just created and is owned by nothing else.
    let mut out = unsafe { std::fs::File::from_raw_fd(tfd) };
    let guard = TempGuard {
        dir: &dir,
        name: &tmp,
        armed: true,
    };
    let limit = std::time::Duration::from_secs(3600);
    let mut child = crate::util::command("gzip")
        .args(["-9", "-n", "-c"])
        .stdin(std::process::Stdio::from(src.try_clone()?))
        .stdout(std::process::Stdio::from(out.try_clone()?))
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("running gzip")?;
    let st = wait_for(&mut child, limit)?;
    anyhow::ensure!(st.success(), "gzip failed ({st}); nothing changed");
    out.sync_all()?;
    // The stored length (mod 2^32) must be the original's: gzip read it all.
    let len = out.metadata()?.len();
    anyhow::ensure!(len >= 18, "gzip wrote no data; nothing changed");
    out.seek(SeekFrom::Start(len - 4))?;
    let mut isize = [0u8; 4];
    out.read_exact(&mut isize)?;
    anyhow::ensure!(
        u32::from_le_bytes(isize) == (f.size & 0xffff_ffff) as u32,
        "the compressed copy of {} is incomplete; nothing changed",
        f.path.display()
    );
    out.seek(SeekFrom::Start(0))?;
    let mut test = crate::util::command("gzip")
        .arg("-t")
        .stdin(std::process::Stdio::from(out.try_clone()?))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("running gzip -t")?;
    let st = wait_for(&mut test, limit)?;
    anyhow::ensure!(
        st.success(),
        "the compressed copy of {} does not test good; nothing changed",
        f.path.display()
    );
    // The original must not have changed while it was read.
    let now = src.metadata()?;
    crate::refuse_unless!(
        now.len() == f.size && now.mtime() == f.mtime,
        "{} changed during compression; kept as it was",
        f.path.display()
    );
    // Our own handle must not count as "open" below.
    drop(src);
    // Owner, mode and times of the original. Without the owner (not root)
    // the copy stays private (0600).
    {
        use std::os::unix::fs::PermissionsExt;
        if std::os::unix::fs::fchown(&out, Some(m.uid()), Some(m.gid())).is_ok() {
            out.set_permissions(std::fs::Permissions::from_mode(m.mode() & 0o7777 & !0o111))?;
        }
        let times = [
            libc::timespec {
                tv_sec: m.atime() as libc::time_t,
                tv_nsec: m.atime_nsec() as _,
            },
            libc::timespec {
                tv_sec: m.mtime() as libc::time_t,
                tv_nsec: m.mtime_nsec() as _,
            },
        ];
        // SAFETY: out is an open file; times is a valid array of two.
        let r = unsafe { libc::futimens(out.as_raw_fd(), times.as_ptr()) };
        anyhow::ensure!(r == 0, "setting times: {}", std::io::Error::last_os_error());
        out.sync_all()?;
    }
    // Publish as <name>.gz: linkat never replaces an existing name.
    // SAFETY: dir is open; both names are NUL-terminated.
    let r = unsafe {
        libc::linkat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            dir.as_raw_fd(),
            gz.as_ptr(),
            0,
        )
    };
    anyhow::ensure!(
        r == 0,
        "creating {}.gz: {}",
        f.path.display(),
        std::io::Error::last_os_error()
    );
    drop(guard);
    // SAFETY: dir is an open directory fd.
    unsafe { libc::fsync(dir.as_raw_fd()) };
    // Remove the original only while it is still the planned file and open
    // nowhere; otherwise take the new copy back.
    let undo_gz = |why: String| -> anyhow::Error {
        let mine = crate::cleanup::fstatat_nofollow(&dir, &gz)
            .ok()
            .zip(out.metadata().ok())
            .is_some_and(|(g, o)| g.st_ino == o.ino() && g.st_dev == o.dev());
        if mine {
            // SAFETY: dir is open; gz is NUL-terminated.
            unsafe { libc::unlinkat(dir.as_raw_fd(), gz.as_ptr(), 0) };
        }
        anyhow::Error::new(crate::util::Refused(why))
    };
    let again = crate::cleanup::fstatat_nofollow(&dir, &name)
        .map_err(|e| undo_gz(format!("{}: {e}; kept as it was", f.path.display())))?;
    if f.matches(&again).is_err() {
        return Err(undo_gz(format!(
            "{} changed during compression; kept as it was",
            f.path.display()
        )));
    }
    let open = crate::cleanup::open_files();
    if !open
        .as_ref()
        .is_some_and(|s| !s.contains(&(again.st_dev, again.st_ino)))
    {
        return Err(undo_gz(format!(
            "{} was opened during compression; kept as it was",
            f.path.display()
        )));
    }
    // SAFETY: dir is open; name is NUL-terminated.
    let r = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    anyhow::ensure!(
        r == 0,
        "{}.gz written, but removing the original failed: {}",
        f.path.display(),
        std::io::Error::last_os_error()
    );
    // SAFETY: dir is an open directory fd.
    unsafe { libc::fsync(dir.as_raw_fd()) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "dux-gz-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("etc/logrotate.d")).unwrap();
        d
    }

    /// A text file of `n` bytes, `days` old.
    fn put(p: &Path, n: usize, days: i64) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let line = b"2026-12-01 12:00:00 INFO request served in 12 ms path=/api/v1/items\n";
        let mut f = std::fs::File::create(p).unwrap();
        let mut left = n;
        while left > 0 {
            let k = left.min(line.len());
            f.write_all(&line[..k]).unwrap();
            left -= k;
        }
        drop(f);
        age(p, days);
    }

    fn age(p: &Path, days: i64) {
        let t = crate::util::now_secs() - days * 86_400;
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        let ts = [
            libc::timespec {
                tv_sec: t as libc::time_t,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: t as libc::time_t,
                tv_nsec: 0,
            },
        ];
        // SAFETY: valid path and array of two timespecs.
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) },
            0
        );
    }

    #[test]
    fn rotated_uncompressed_names() {
        for (n, base) in [
            ("app.log.1", "app.log"),
            ("syslog.2", "syslog"),
            ("dpkg.log-20261120", "dpkg.log"),
            ("app.log.2026-01-01", "app.log"),
            ("app-2026-01-01", "app"),
            ("access.log_2026-01-01-17", "access.log"),
        ] {
            assert_eq!(rotated_uncompressed(n).as_deref(), Some(base), "{n}");
        }
        for n in [
            "app.log",
            "app.log.1.gz",
            "syslog.2.xz",
            "x.log.3.zst",
            "y.log.1.bz2",
            "app.log.dux-tail",
            ".app.log.1.dux-gz",
            "backup.tar.1",
            "db.sqlite.1",
            "app.log.old",
            "app.log.12345",
        ] {
            assert_eq!(rotated_uncompressed(n), None, "{n}");
        }
    }

    #[test]
    fn candidates_follow_every_rule() {
        let r = tmp("cand");
        let log = r.join("var/log");
        std::fs::write(r.join("etc/logrotate.conf"), "include /etc/logrotate.d\n").unwrap();
        std::fs::write(
            r.join("etc/logrotate.d/delayed"),
            "/var/log/delayed.log {\n compress\n delaycompress\n}\n",
        )
        .unwrap();
        put(&log.join("app.log.1"), 200 << 10, 3);
        put(&log.join("app.log.2"), 200 << 10, 4);
        put(&log.join("young.log.1"), 200 << 10, 0);
        put(&log.join("tiny.log.1"), 1 << 10, 3);
        put(&log.join("done.log.1"), 200 << 10, 3);
        std::fs::write(log.join("done.log.1.gz"), b"x").unwrap();
        put(&log.join("auth.log.1"), 200 << 10, 3);
        put(&log.join("active.log"), 200 << 10, 3);
        put(&log.join("delayed.log.1"), 200 << 10, 2);
        put(&log.join("delayed.log.2"), 200 << 10, 3);
        put(&log.join("nginx/access.log.2026-01-01"), 200 << 10, 3);
        put(&log.join("linked.log.1"), 200 << 10, 3);
        std::fs::hard_link(log.join("linked.log.1"), r.join("other-link")).unwrap();
        let bin = log.join("bin.log.1");
        std::fs::write(&bin, vec![0u8; 200 << 10]).unwrap();
        age(&bin, 3);
        put(&r.join("srv/app/logs/out.log.1"), 200 << 10, 3);
        put(&r.join("srv/app/data.1"), 200 << 10, 3);
        put(&log.join("open.log.1"), 200 << 10, 3);
        let om = std::fs::metadata(log.join("open.log.1")).unwrap();
        let open: HashSet<(u64, u64)> = [(om.dev(), om.ino())].into();
        let cfg = Config::load(&r);
        let found = vec![LogFile {
            path: "/srv/app/logs/out.log".into(),
            bytes: 20 << 20,
            mtime: 0,
            kind: crate::insight::LogKind::App,
            rotated: false,
            protected: false,
            per_min: None,
            writer: None,
            service: None,
            container: None,
        }];
        let now = crate::util::now_secs();
        let c = candidates(&cfg, Path::new("/"), &found, &open, now);
        let mut names: Vec<String> = c
            .iter()
            .map(|c| cfg.host(&c.path).to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "/srv/app/logs/out.log.1",
                "/var/log/app.log.1",
                "/var/log/app.log.2",
                "/var/log/delayed.log.2",
                "/var/log/nginx/access.log.2026-01-01",
            ]
        );
        assert!(c.iter().all(|x| x.frees() > 0 && x.frees() < x.disk));
        // Only under the folder asked for.
        let c = candidates(&cfg, Path::new("/srv"), &found, &open, now);
        assert_eq!(c.len(), 1);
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

    fn gunzip(p: &Path) -> Vec<u8> {
        let out = std::process::Command::new("gzip")
            .args(["-d", "-c"])
            .arg(p)
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    }

    #[test]
    fn compress_keeps_content_mode_and_times_and_removes_the_original() {
        if crate::util::which("gzip").is_none() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let r = tmp("gz");
        let p = r.join("var/log/app.log.1");
        put(&p, 300 << 10, 3);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = std::fs::read(&p).unwrap();
        let m = std::fs::metadata(&p).unwrap();
        let audit = r.join("audit.log");
        crate::cleanup::set_test_audit_log(Some(audit.clone()));
        let c = Candidate {
            path: p.clone(),
            bytes: m.len(),
            disk: m.blocks() * 512,
            mtime: m.mtime(),
            dev: m.dev(),
            ino: m.ino(),
        };
        let it = item(&c);
        assert_eq!(it.provenance, Provenance::CompressRotated);
        assert!(crate::cleanup::check(&it)
            .unwrap()
            .starts_with("would compress"));
        crate::cleanup::apply(&it).unwrap();
        let gz = gz_path(&p);
        assert!(!p.exists() && gz.exists());
        assert_eq!(gunzip(&gz), before);
        let g = std::fs::metadata(&gz).unwrap();
        assert_eq!(g.mode() & 0o7777, 0o640);
        assert_eq!(g.mtime(), m.mtime());
        assert_eq!((g.uid(), g.gid()), (m.uid(), m.gid()));
        assert!(g.len() < m.len() / 5, "text compresses well");
        let left: Vec<_> = std::fs::read_dir(r.join("var/log"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 1, "no temp file left: {left:?}");
        let a = std::fs::read_to_string(&audit).unwrap();
        assert!(
            a.contains("compress_rotated_log") && a.contains("\"ok\":true"),
            "{a}"
        );
        crate::cleanup::set_test_audit_log(None);
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn compress_refuses_changed_replaced_existing_and_protected() {
        if crate::util::which("gzip").is_none() {
            return;
        }
        let r = tmp("gzno");
        let p = r.join("var/log/app.log.1");
        put(&p, 100 << 10, 3);
        // Changed after planning.
        let f = planned(&p);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"more\n")
            .unwrap();
        assert!(compress(&f).is_err());
        assert!(p.exists() && !gz_path(&p).exists());
        // Replaced by another file under the same name.
        let f = planned(&p);
        std::fs::remove_file(&p).unwrap();
        put(&p, 100 << 10, 3);
        assert!(compress(&f).is_err());
        assert!(p.exists());
        // A .gz already there is never replaced.
        let f = planned(&p);
        std::fs::write(gz_path(&p), b"keep").unwrap();
        assert!(format!("{:#}", compress(&f).unwrap_err()).contains("already exists"));
        assert_eq!(std::fs::read(gz_path(&p)).unwrap(), b"keep");
        // Protected, binary, active or a symlinked folder: refused.
        let a = r.join("var/log/auth.log.1");
        put(&a, 100 << 10, 3);
        assert!(compress(&planned(&a)).is_err());
        let b = r.join("var/log/bin.log.1");
        std::fs::write(&b, vec![0u8; 100 << 10]).unwrap();
        assert!(format!("{:#}", compress(&planned(&b)).unwrap_err()).contains("binary"));
        let act = r.join("var/log/active.log");
        put(&act, 100 << 10, 3);
        assert!(compress(&planned(&act)).is_err());
        std::os::unix::fs::symlink(r.join("var/log"), r.join("link")).unwrap();
        let via = r.join("link/app.log.1");
        let mut f = planned(&p);
        f.path = via;
        std::fs::remove_file(gz_path(&p)).unwrap();
        assert!(compress(&f).is_err());
        assert!(p.exists());
        // An open file is refused.
        let o = r.join("var/log/open.log.1");
        put(&o, 100 << 10, 3);
        let _held = std::fs::File::open(&o).unwrap();
        assert!(format!("{:#}", compress(&planned(&o)).unwrap_err()).contains("open"));
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn picked_paths_build_checked_items() {
        let r = tmp("pick");
        let p = r.join("var/log/app.log.1");
        put(&p, 100 << 10, 3);
        let now = crate::util::now_secs();
        let it = item_for_path(&p.to_string_lossy(), now).unwrap();
        assert!(it.what.starts_with("compress rotated log"));
        assert!(item_for_path(&r.join("var/log/app.log").to_string_lossy(), now).is_err());
        put(&r.join("var/log/new.log.1"), 100 << 10, 0);
        assert!(item_for_path(&r.join("var/log/new.log.1").to_string_lossy(), now).is_err());
        std::fs::remove_dir_all(&r).unwrap();
    }
}
