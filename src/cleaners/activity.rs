//! Shared process observation and non-blocking lock probes (C03, C04).
//! One `ProcessTable` is collected per planning pass and borrowed by all
//! candidate instances. Never removes locks or stops processes.

use super::schema::{ActivityReq, ActivityScope};
use std::collections::{BTreeSet, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct ProcessRow {
    pub pid: u32,
    pub uid: u32,
    pub comm: String,
    pub cwd: Option<PathBuf>,
    pub exe: Option<PathBuf>,
    pub fd_targets: Vec<PathBuf>,
    pub fd_inodes: HashSet<(u64, u64)>,
    pub maps: Vec<PathBuf>,
}

impl ProcessRow {
    #[cfg(test)]
    pub fn test_row(pid: u32, uid: u32, comm: &str) -> Self {
        Self {
            pid,
            uid,
            comm: comm.to_string(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ProcessTable {
    pub rows: Vec<ProcessRow>,
    pub partial_uids: BTreeSet<u32>,
    /// True when a PID's UID itself could not be read due to non-ENOENT error.
    pub partial_any: bool,
}

fn is_exit_err(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::EINVAL)
}

fn clean_link(p: PathBuf) -> Option<PathBuf> {
    let s = p.as_os_str().as_encoded_bytes();
    let s = std::str::from_utf8(s).ok()?;
    if !s.starts_with('/') {
        return None;
    }
    let trimmed = s.strip_suffix(" (deleted)").unwrap_or(s);
    Some(PathBuf::from(trimmed))
}

impl ProcessTable {
    /// Collect one process observation from `proc_root` ("/proc" in production).
    /// `ENOENT`/`EINVAL` during enumeration means an exited process or kernel
    /// thread link and is dropped; permission/I/O errors record partial
    /// visibility so in-scope probes fail closed.
    pub fn collect(proc_root: &Path) -> Result<Self, String> {
        let rd = std::fs::read_dir(proc_root)
            .map_err(|e| format!("cannot enumerate {}: {e}", proc_root.display()))?;
        let mut t = ProcessTable::default();
        for entry in rd {
            let Ok(entry) = entry else {
                t.partial_any = true;
                continue;
            };
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.is_empty() || !name_s.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(pid) = name_s.parse::<u32>() else {
                continue;
            };
            let pdir = entry.path();
            let uid = match std::fs::metadata(&pdir) {
                Ok(m) => m.uid(),
                Err(e) if is_exit_err(&e) => continue,
                Err(_) => {
                    t.partial_any = true;
                    continue;
                }
            };
            let comm = std::fs::read_to_string(pdir.join("comm"))
                .unwrap_or_default()
                .trim_end_matches('\n')
                .to_string();
            let mut row = ProcessRow {
                pid,
                uid,
                comm,
                ..Default::default()
            };
            let mut partial = false;
            match std::fs::read_link(pdir.join("cwd")) {
                Ok(p) => row.cwd = clean_link(p),
                Err(e) if is_exit_err(&e) => {}
                Err(_) => partial = true,
            }
            match std::fs::read_link(pdir.join("exe")) {
                Ok(p) => row.exe = clean_link(p),
                Err(e) if is_exit_err(&e) => {}
                Err(_) => partial = true,
            }
            match std::fs::read_dir(pdir.join("fd")) {
                Ok(fds) => {
                    for fd in fds {
                        let Ok(fd) = fd else {
                            partial = true;
                            continue;
                        };
                        let fp = fd.path();
                        match std::fs::metadata(&fp) {
                            Ok(m) => {
                                row.fd_inodes.insert((m.dev(), m.ino()));
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => partial = true,
                        }
                        if let Ok(target) = std::fs::read_link(&fp) {
                            if let Some(p) = clean_link(target) {
                                row.fd_targets.push(p);
                            }
                        }
                    }
                }
                Err(e) if is_exit_err(&e) => {
                    // Process exited mid-scan: drop the row entirely.
                    continue;
                }
                Err(_) => partial = true,
            }
            match std::fs::read_to_string(pdir.join("maps")) {
                Ok(maps) => {
                    for line in maps.lines() {
                        if let Some(idx) = line.find(" /") {
                            let rest = &line[idx + 1..];
                            if let Some(p) = clean_link(PathBuf::from(rest)) {
                                row.maps.push(p);
                            }
                        }
                    }
                }
                Err(e) if is_exit_err(&e) => {}
                Err(_) => partial = true,
            }
            if partial {
                t.partial_uids.insert(uid);
            }
            t.rows.push(row);
        }
        Ok(t)
    }

    fn partial_blocks(&self, owner_uid: u32, scope: ActivityScope) -> bool {
        if self.partial_any {
            return true;
        }
        match scope {
            ActivityScope::System => !self.partial_uids.is_empty(),
            ActivityScope::Owner => {
                self.partial_uids.contains(&owner_uid) || self.partial_uids.contains(&0)
            }
        }
    }

    /// Process-only portion of eligibility (path/inode touches and comm matches).
    pub fn evaluate_processes(
        &self,
        target: &Path,
        target_inodes: Option<&HashSet<(u64, u64)>>,
        owner_uid: u32,
        req: &ActivityReq,
    ) -> (ProbeState, Vec<String>) {
        let mut reasons = Vec::new();
        for row in &self.rows {
            let comm_hit = !row.comm.is_empty()
                && req.processes.iter().any(|p| p == &row.comm)
                && (req.scope == ActivityScope::System || row.uid == owner_uid || row.uid == 0);
            let touches_path = |p: &PathBuf| p.as_path() == target || p.starts_with(target);
            let path_hit = row.cwd.as_ref().is_some_and(touches_path)
                || row.exe.as_ref().is_some_and(touches_path)
                || row.fd_targets.iter().any(touches_path)
                || row.maps.iter().any(touches_path);
            let inode_hit =
                target_inodes.is_some_and(|set| row.fd_inodes.iter().any(|ino| set.contains(ino)));
            if comm_hit {
                reasons.push(format!(
                    "process {} (pid {}) matches activity rule",
                    row.comm, row.pid
                ));
            } else if path_hit || inode_hit {
                reasons.push(format!(
                    "pid {} has open/cwd/exe/map activity in target",
                    row.pid
                ));
            }
        }
        if !reasons.is_empty() {
            return (ProbeState::Busy, reasons);
        }
        if self.partial_blocks(owner_uid, req.scope) {
            return (
                ProbeState::Unknown,
                vec!["partial process visibility for in-scope uid".into()],
            );
        }
        (ProbeState::Idle, Vec::new())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockProbe {
    Free,
    Held,
    Unknown,
}

/// Non-blocking `flock` probe on a lock file (C03.2). Opens read-only with
/// `O_NOFOLLOW`, checks `S_ISREG`, tries `LOCK_EX | LOCK_NB` and releases any
/// acquired lock immediately. Never creates or unlinks a lock file.
pub fn probe_lock(path: &Path) -> LockProbe {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return LockProbe::Unknown;
    }
    let Ok(cpath) = std::ffi::CString::new(bytes) else {
        return LockProbe::Unknown;
    };
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: cpath is NUL-terminated; fd checked for < 0 and closed on every path.
    let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
    if fd < 0 {
        return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
            LockProbe::Free
        } else {
            LockProbe::Unknown
        };
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let ok_fstat = unsafe { libc::fstat(fd, &mut st) } == 0;
    if !ok_fstat || st.st_mode & libc::S_IFMT != libc::S_IFREG {
        unsafe { libc::close(fd) };
        return LockProbe::Unknown;
    }
    // SAFETY: fd valid and open for this block; flock is non-blocking.
    let r = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if r == 0 {
        unsafe {
            libc::flock(fd, libc::LOCK_UN);
            libc::close(fd);
        }
        LockProbe::Free
    } else {
        let err = std::io::Error::last_os_error().raw_os_error();
        unsafe { libc::close(fd) };
        if err == Some(libc::EWOULDBLOCK) || err == Some(libc::EAGAIN) {
            LockProbe::Held
        } else {
            LockProbe::Unknown
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeState {
    Idle,
    Busy,
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProbeReport {
    pub state: ProbeState,
    pub lock_held: bool,
    pub reason_code: Option<&'static str>,
    pub details: Vec<String>,
}

/// Full activity evaluation for one instance target: lock probes resolved
/// against `lock_base`, then process/inode checks against `target` and
/// `target_inodes`.
pub fn evaluate(
    table: &ProcessTable,
    target: &Path,
    target_inodes: Option<&HashSet<(u64, u64)>>,
    lock_base: &Path,
    owner_uid: u32,
    req: &ActivityReq,
) -> ProbeReport {
    let mut lock_unknown = false;
    for rel in &req.lock_files {
        let p = lock_base.join(rel);
        match probe_lock(&p) {
            LockProbe::Held => {
                return ProbeReport {
                    state: ProbeState::Busy,
                    lock_held: true,
                    reason_code: Some("lock_held"),
                    details: vec![format!("lock held on {rel}")],
                };
            }
            LockProbe::Unknown => lock_unknown = true,
            LockProbe::Free => {}
        }
    }
    let (state, details) = table.evaluate_processes(target, target_inodes, owner_uid, req);
    match state {
        ProbeState::Busy => ProbeReport {
            state: ProbeState::Busy,
            lock_held: false,
            reason_code: Some("busy"),
            details,
        },
        ProbeState::Unknown => ProbeReport {
            state: ProbeState::Unknown,
            lock_held: false,
            reason_code: Some("visibility_unknown"),
            details,
        },
        ProbeState::Idle if lock_unknown => ProbeReport {
            state: ProbeState::Unknown,
            lock_held: false,
            reason_code: Some("visibility_unknown"),
            details: vec!["lock probe could not verify lock safety".into()],
        },
        ProbeState::Idle => ProbeReport {
            state: ProbeState::Idle,
            lock_held: false,
            reason_code: None,
            details: Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(procs: &[&str], scope: ActivityScope) -> ActivityReq {
        ActivityReq {
            processes: procs.iter().map(|s| s.to_string()).collect(),
            lock_files: Vec::new(),
            scope,
        }
    }

    fn report(p: ProcessRow) -> ProcessTable {
        ProcessTable {
            rows: vec![p],
            ..Default::default()
        }
    }

    #[test]
    fn cwd_and_open_child_and_boundary_matching() {
        let mut r = ProcessRow::test_row(10, 1000, "builder");
        r.cwd = Some(PathBuf::from("/srv/cache/sub"));
        let t = report(r);
        assert_eq!(
            t.evaluate_processes(
                Path::new("/srv/cache"),
                None,
                1000,
                &req(&[], ActivityScope::Owner)
            )
            .0,
            ProbeState::Busy
        );
        // Path boundary: /srv/cache2 must NOT match /srv/cache.
        assert_eq!(
            t.evaluate_processes(
                Path::new("/srv/cache2"),
                None,
                1000,
                &req(&[], ActivityScope::Owner)
            )
            .0,
            ProbeState::Idle
        );
        assert_eq!(
            t.evaluate_processes(
                Path::new("/srv/other"),
                None,
                1000,
                &req(&[], ActivityScope::Owner)
            )
            .0,
            ProbeState::Idle
        );

        let mut child = ProcessRow::test_row(11, 1001, "child");
        child
            .fd_targets
            .push(PathBuf::from("/srv/cache/file.crate"));
        child.maps.push(PathBuf::from("/srv/cache/mapped.bin"));
        let t2 = report(child);
        assert_eq!(
            t2.evaluate_processes(
                Path::new("/srv/cache"),
                None,
                1000,
                &req(&[], ActivityScope::Owner)
            )
            .0,
            ProbeState::Busy
        );

        // Inode identity catches bind-mount aliases even when path differs.
        let mut alias = ProcessRow::test_row(12, 1001, "writer");
        alias.fd_inodes.insert((8, 4242));
        let mut inos = HashSet::new();
        inos.insert((8, 4242));
        let mut other_inos = HashSet::new();
        other_inos.insert((8, 9999));
        assert_eq!(
            report(alias.clone())
                .evaluate_processes(
                    Path::new("/mnt/alias"),
                    Some(&inos),
                    1000,
                    &req(&[], ActivityScope::Owner)
                )
                .0,
            ProbeState::Busy
        );
        assert_eq!(
            report(alias)
                .evaluate_processes(
                    Path::new("/mnt/alias"),
                    Some(&other_inos),
                    1000,
                    &req(&[], ActivityScope::Owner)
                )
                .0,
            ProbeState::Idle
        );
    }

    #[test]
    fn process_name_scope_owner_vs_system() {
        let other_user = report(ProcessRow::test_row(20, 1001, "cargo"));
        assert_eq!(
            other_user
                .evaluate_processes(
                    Path::new("/home/a/.cargo"),
                    None,
                    1000,
                    &req(&["cargo"], ActivityScope::Owner)
                )
                .0,
            ProbeState::Idle,
            "unrelated user's cargo does not block owner's cache under owner scope"
        );
        let root_cargo = report(ProcessRow::test_row(21, 0, "cargo"));
        assert_eq!(
            root_cargo
                .evaluate_processes(
                    Path::new("/home/a/.cargo"),
                    None,
                    1000,
                    &req(&["cargo"], ActivityScope::Owner)
                )
                .0,
            ProbeState::Busy,
            "root process still blocks user cache"
        );
        assert_eq!(
            other_user
                .evaluate_processes(
                    Path::new("/home/a/.cargo"),
                    None,
                    1000,
                    &req(&["cargo"], ActivityScope::System)
                )
                .0,
            ProbeState::Busy
        );
    }

    #[test]
    fn partial_visibility_scoping_and_eperm_vs_enoent() {
        let mut t = ProcessTable::default();
        t.partial_uids.insert(1002);
        // Unrelated non-root UID partial does not block owner-scoped target.
        assert_eq!(
            t.evaluate_processes(
                Path::new("/home/a/c"),
                None,
                1000,
                &req(&[], ActivityScope::Owner)
            )
            .0,
            ProbeState::Idle
        );
        // Same UID or root partial blocks owner-scoped target.
        t.partial_uids.insert(1000);
        assert_eq!(
            t.evaluate_processes(
                Path::new("/home/a/c"),
                None,
                1000,
                &req(&[], ActivityScope::Owner)
            )
            .0,
            ProbeState::Unknown
        );
        let mut tr = ProcessTable::default();
        tr.partial_uids.insert(0);
        assert_eq!(
            tr.evaluate_processes(
                Path::new("/home/a/c"),
                None,
                1000,
                &req(&[], ActivityScope::Owner)
            )
            .0,
            ProbeState::Unknown
        );
        // Any partial blocks system-scoped target.
        assert_eq!(
            t.evaluate_processes(
                Path::new("/var/cache"),
                None,
                0,
                &req(&[], ActivityScope::System)
            )
            .0,
            ProbeState::Unknown
        );
    }

    #[test]
    fn real_proc_collect_has_no_false_partial_from_kernel_threads() {
        let t = ProcessTable::collect(Path::new("/proc")).expect("read /proc");
        // On Linux with kernel threads, cwd/exe ENOENT must not mark uid 0 partial.
        assert!(
            !t.partial_uids.contains(&0),
            "kernel threads/zombies must not mark uid 0 partially visible"
        );
        assert!(!t.rows.is_empty(), "our own process should appear");
        assert!(t.rows.iter().any(|r| r.pid == std::process::id()));
        assert!(ProcessTable::collect(Path::new("/nonexistent-proc-root-does-not-exist")).is_err());
    }

    #[test]
    fn lock_probes_held_stale_symlink_and_directory() {
        let dir = std::env::temp_dir().join(format!("dux-locktest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join(".package-cache");

        // Missing lock = free.
        assert_eq!(probe_lock(&lock), LockProbe::Free);

        // Stale lock file present without a held flock = free (C03.2).
        std::fs::write(&lock, b"stale").unwrap();
        assert_eq!(probe_lock(&lock), LockProbe::Free);

        // Held flock in this process = Held (LOCK_EX is per open file description).
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
            .unwrap();
        assert_eq!(
            unsafe {
                libc::flock(
                    std::os::unix::io::AsRawFd::as_raw_fd(&f),
                    libc::LOCK_EX | libc::LOCK_NB,
                )
            },
            0
        );
        assert_eq!(probe_lock(&lock), LockProbe::Held);
        let base = dir.join("base");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(base.join(".cargo")).unwrap();
        std::fs::rename(&lock, base.join(".cargo/.package-cache")).unwrap();
        // Keep the lock held on the renamed inode.
        let mut r = req(&[], ActivityScope::Owner);
        r.lock_files.push(".cargo/.package-cache".into());
        let rep = evaluate(&ProcessTable::default(), &base, None, &base, 0, &r);
        assert_eq!(rep.state, ProbeState::Busy);
        assert!(rep.lock_held);
        assert_eq!(rep.reason_code, Some("lock_held"));

        unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&f), libc::LOCK_UN) };
        drop(f);
        assert_eq!(
            probe_lock(&base.join(".cargo/.package-cache")),
            LockProbe::Free
        );

        // Symlink lock file -> Unknown (O_NOFOLLOW), never followed.
        let target_file = dir.join("real");
        std::fs::write(&target_file, b"x").unwrap();
        let sym = dir.join("sym.lock");
        std::os::unix::fs::symlink(&target_file, &sym).unwrap();
        assert_eq!(probe_lock(&sym), LockProbe::Unknown);

        // Directory at lock path -> Unknown (non-regular).
        assert_eq!(probe_lock(&base), LockProbe::Unknown);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
