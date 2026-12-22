use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

pub struct DeletedOpen {
    pub pid: i32,
    pub process: String,
    pub uid: u32,
    pub size: i64,
    pub path: String,
    pub dev: u64,
    pub ino: u64,
}

/// Deleted-but-open files on the filesystem `dev`, each file counted once
/// however many processes hold it (spec RT-6): (total bytes, top `n` lines).
pub fn summary_on(all: &[DeletedOpen], dev: u64, n: usize) -> (u64, Vec<String>) {
    let mut by_file: HashMap<u64, (i64, String, Vec<String>)> = HashMap::new();
    for d in all.iter().filter(|d| d.dev == dev) {
        let e = by_file
            .entry(d.ino)
            .or_insert((d.size, d.path.clone(), Vec::new()));
        let who = format!("{} ({})", d.process, d.pid);
        if !e.2.contains(&who) {
            e.2.push(who);
        }
    }
    let total: u64 = by_file.values().map(|(s, _, _)| (*s).max(0) as u64).sum();
    let mut v: Vec<(i64, String, Vec<String>)> = by_file.into_values().collect();
    v.sort_by_key(|x| std::cmp::Reverse(x.0));
    let lines = v
        .into_iter()
        .take(n)
        .map(|(s, p, who)| format!("{} {} held by {}", crate::util::human(s), p, who.join(", ")))
        .collect();
    (total, lines)
}

/// Scan /proc/<pid>/fd for deleted-but-open files still consuming disk.
/// MVP: no eBPF. Requires root to see other users' fds.
pub fn deleted_open() -> Result<Vec<DeletedOpen>> {
    // Aggregate by (pid, dev, inode) so dup fds aren't double counted — inode
    // numbers collide across devices, so dev must be part of the key.
    let mut seen: HashMap<(i32, u64, u64), DeletedOpen> = HashMap::new();

    for entry in fs::read_dir("/proc")?.flatten() {
        let name = entry.file_name();
        let pid: i32 = match name.to_string_lossy().parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let fd_dir = entry.path().join("fd");
        let rd = match fs::read_dir(&fd_dir) {
            Ok(r) => r,
            Err(_) => continue, // process gone or no permission
        };
        let process = read_comm(pid);
        let uid = read_uid(&entry.path());

        for fd in rd.flatten() {
            let link = match fs::read_link(fd.path()) {
                Ok(l) => l,
                Err(_) => continue,
            };
            let s = link.to_string_lossy();
            if !s.ends_with(" (deleted)") {
                continue;
            }
            // memfd, POSIX shared memory and SysV segments live in RAM, not on disk.
            if s.starts_with("/memfd:") || s.starts_with("/dev/shm/") || s.starts_with("/SYSV") {
                continue;
            }
            // stat the fd to get real size + inode (link target is gone)
            let meta = match fs::metadata(fd.path()) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if !meta.is_file() {
                continue;
            }
            let ino = meta.ino();
            let dev = meta.dev();
            // Guard against a false positive: a STILL-PRESENT file whose name
            // literally ends in " (deleted)" produces the identical link text (the
            // kernel only APPENDS the suffix for truly-unlinked fds, it doesn't add
            // one here). The disambiguator: for a present file the FULL link target
            // (`link`, suffix included) is its real path and still resolves to THIS
            // inode; for a genuine deletion that path no longer exists.
            if let Ok(m2) = fs::symlink_metadata(&link) {
                if m2.ino() == ino && m2.dev() == dev {
                    continue;
                }
            }
            // Strip exactly ONE trailing " (deleted)" (the kernel's suffix), not a
            // repeated run — a genuinely-deleted file literally named `x (deleted)`
            // links as `x (deleted) (deleted)` and must display as `x (deleted)`.
            let clean = s.strip_suffix(" (deleted)").unwrap_or(&s).to_string();
            // report ALLOCATED disk (blocks*512), not apparent size — a sparse
            // deleted file doesn't pin its apparent size on disk.
            // One fd on a stale/unresponsive mount must not abort the whole
            // scan; skip entries whose size cannot be read.
            let size = match crate::util::allocated_bytes(&meta) {
                Ok(s) => s,
                Err(_) => continue,
            };
            seen.entry((pid, dev, ino)).or_insert(DeletedOpen {
                pid,
                process: process.clone(),
                uid,
                size,
                path: clean,
                dev,
                ino,
            });
        }
    }

    let mut out: Vec<DeletedOpen> = seen.into_values().collect();
    out.sort_by_key(|d| std::cmp::Reverse(d.size));
    Ok(out)
}

fn read_comm(pid: i32) -> String {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "?".to_string())
}

fn read_uid(proc_path: &PathBuf) -> u32 {
    fs::metadata(proc_path).map(|m| m.uid()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(pid: i32, dev: u64, ino: u64, size: i64, path: &str) -> DeletedOpen {
        DeletedOpen {
            pid,
            process: format!("p{pid}"),
            uid: 0,
            size,
            path: path.into(),
            dev,
            ino,
        }
    }

    #[test]
    fn a_file_held_by_two_processes_counts_once_and_other_disks_are_left_out() {
        let all = vec![
            d(1, 8, 10, 5 << 30, "/var/log/a.log"),
            d(2, 8, 10, 5 << 30, "/var/log/a.log"),
            d(3, 8, 11, 1 << 30, "/var/log/b.log"),
            d(4, 9, 10, 7 << 30, "/data/x"),
        ];
        let (total, lines) = summary_on(&all, 8, 3);
        assert_eq!(total, 6 << 30);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].contains("/var/log/a.log")
                && lines[0].contains("p1 (1)")
                && lines[0].contains("p2 (2)")
        );
    }
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};

    #[test]
    fn deleted_open_deduplicates_fds_and_keeps_a_literal_deleted_suffix() {
        let root = std::env::temp_dir().join(format!(
            "dux-deleted-open-{}-{}",
            std::process::id(),
            crate::util::now_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let removed = root.join("actually-removed (deleted)");
        let literal = root.join("still-present (deleted)");
        let mut file = fs::File::create(&removed).unwrap();
        file.write_all(&vec![0x5a; 64 * 1024]).unwrap();
        drop(file);
        fs::write(&literal, b"still present").unwrap();
        let removed_fd = fs::File::open(&removed).unwrap();
        let literal_fd = fs::File::open(&literal).unwrap();
        // A duplicated descriptor must not duplicate the reclaimed byte count.
        // SAFETY: removed_fd is a live owned descriptor; dup returns a new fd.
        let duplicate_fd = unsafe { libc::dup(removed_fd.as_raw_fd()) };
        assert!(duplicate_fd >= 0);
        // SAFETY: the test asserts dup succeeded, transferring its unique fd to File.
        let _duplicate = unsafe { fs::File::from_raw_fd(duplicate_fd) };
        fs::remove_file(&removed).unwrap();

        let rows = deleted_open().unwrap();
        let own_pid = std::process::id() as i32;
        let removed_display = removed.to_string_lossy().into_owned();
        let literal_display = literal.to_string_lossy().into_owned();
        let removed_rows: Vec<_> = rows
            .iter()
            .filter(|row| row.pid == own_pid && row.path == removed_display)
            .collect();
        assert_eq!(removed_rows.len(), 1, "dup fds count as one unlinked inode");
        assert!(removed_rows[0].size >= 64 * 1024);
        assert!(
            rows.iter()
                .all(|row| row.pid != own_pid || row.path != literal_display),
            "a live path whose name ends in the kernel's deleted suffix is not unlinked"
        );
        assert!(!removed.exists());
        assert!(literal.exists());

        drop(literal_fd);
        drop(removed_fd);
        drop(_duplicate);
        let _ = fs::remove_dir_all(root);
    }
}
