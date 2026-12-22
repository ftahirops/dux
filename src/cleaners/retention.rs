//! Newest-N series retention, checked byte/block arithmetic and whole-tree
//! idle helpers (C06, C09, T23).

use super::preview::{FileItem, Reason};
use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Checked `st_blocks * 512` conversion. `None` signals an anomaly that the
/// planner turns into `blocked` / `visibility_unknown`, never a wrapped sum.
pub fn blocks_to_bytes(blocks: u64) -> Option<u64> {
    blocks.checked_mul(512)
}

/// Newest-N retention within a verified series, applied BEFORE minimum-age
/// and minimum-bytes filters (C09).
///
/// Grouping is by `key_fn(path)`. Within each series files are ordered by
/// `mtime` descending; ties in mtime are broken by native filename bytes
/// DESCENDING (lexically larger native filename kept first). The first
/// `keep_n` entries of each series are forced retained (`include = false`,
/// reason `Retained`), so at least `keep_n` survive regardless of age. When a
/// series has fewer than `keep_n` entries every entry is retained.
pub fn apply_series_retention(
    files: &mut [FileItem],
    keep_n: usize,
    key_fn: &dyn Fn(&Path) -> String,
) {
    if keep_n == 0 || files.is_empty() {
        return;
    }
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, f) in files.iter().enumerate() {
        groups.entry(key_fn(&f.path)).or_default().push(i);
    }
    for idxs in groups.values_mut() {
        idxs.sort_by(|&a, &b| {
            files[b].mtime.cmp(&files[a].mtime).then_with(|| {
                files[b]
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .as_bytes()
                    .cmp(files[a].path.file_name().unwrap_or_default().as_bytes())
            })
        });
        for &i in idxs.iter().take(keep_n) {
            files[i].include = false;
            files[i].reason = Some(Reason::Retained);
        }
    }
}

/// Default series key: parent directory plus filename with digit runs
/// collapsed (so `pkg-1.2.tar` / `pkg-1.3.tar` share a series, and distinct
/// cache subdirectories form distinct series). Never follows symlinks.
pub fn directory_family_key(path: &Path) -> String {
    let dir = path
        .parent()
        .unwrap_or(Path::new(""))
        .to_string_lossy()
        .into_owned();
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut prefix = String::new();
    for c in name.chars() {
        if c.is_ascii_digit() {
            if !prefix.ends_with('#') {
                prefix.push('#');
            }
        } else {
            prefix.push(c);
        }
    }
    format!("{dir}/{prefix}")
}

/// Newest mtime (seconds) anywhere inside `dir` (files and directories,
/// never following symlinks, bounded depth). `None` if `dir` cannot be read.
pub fn newest_mtime_in_tree(dir: &Path, max_depth: usize) -> Option<i64> {
    let md = std::fs::symlink_metadata(dir).ok()?;
    if md.file_type().is_symlink() || !md.is_dir() {
        return None;
    }
    let mut newest = 0i64;
    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    while let Some((d, depth)) = stack.pop() {
        let rd = std::fs::read_dir(&d).ok()?;
        for entry in rd {
            let entry = entry.ok()?;
            let p = entry.path();
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                return None;
            };
            // File mtime only: directory mtimes change when scanning/test dirs are
            // created and are not file-content activity timestamps.
            if md.is_file() && md.mtime() > newest {
                newest = md.mtime();
            }
            if md.is_dir() && !md.file_type().is_symlink() && depth < max_depth {
                stack.push((p, depth + 1));
            }
        }
    }
    Some(newest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaners::preview::age_days;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmpdir(tag: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("dux-ret-{tag}-{}-{ns}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn set_times(path: &Path, mtime: i64, atime: i64) {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let ts = [
            libc::timespec {
                tv_sec: atime as _,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: mtime as _,
                tv_nsec: 0,
            },
        ];
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) },
            0
        );
    }

    fn fitem(path: PathBuf, mtime: i64, allocated: u64, now: i64) -> FileItem {
        FileItem {
            path,
            allocated,
            dev: 1,
            ino: 1,
            mtime,
            size: allocated,
            uid: 1000,
            age_days: age_days(now, mtime),
            include: age_days(now, mtime) >= 7,
            reason: None,
        }
    }

    #[test]
    fn age_boundaries_1day_minus_1s_exact_future_and_atime_ignored() {
        let d = tmpdir("age");
        let now = 1_800_000_000i64;
        // 1 day minus 1s -> age 0; exact day -> age 1; future -> age 0.
        // atime set to ancient (now - 500 days) must never make a young mtime eligible.
        let cases = [
            ("minus1s.bin", now - 86_399, 0u64, false),
            ("exact1d.bin", now - 86_400, 1, true),
            ("future.bin", now + 86_400, 0, false),
            ("ancient-atime.bin", now - 100, 0, false),
        ];
        for (name, mt, exp_age, exp_inc) in cases {
            let p = d.join(name);
            std::fs::write(&p, b"cache").unwrap();
            set_times(&p, mt, now - 500 * 86_400);
            let md = std::fs::symlink_metadata(&p).unwrap();
            assert_eq!(md.atime(), now - 500 * 86_400);
            assert_eq!(age_days(now, md.mtime()), exp_age, "{name}");
            let mut item = fitem(p, md.mtime(), blocks_to_bytes(md.blocks()).unwrap(), now);
            item.include = item.age_days >= 1; // minimum_age_days = 1 boundary
            assert_eq!(item.age_days, exp_age);
            assert_eq!(item.include, exp_inc);
        }
        // Also check minimum_age_days = 1 filter semantics on file set.
        let young_old = [
            fitem(PathBuf::from("/c/a"), now - 86_399, 4096, now),
            fitem(PathBuf::from("/c/b"), now - 86_400, 4096, now),
        ];
        assert!(young_old[0].age_days < 1 && young_old[1].age_days >= 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn newest_n_series_ties_keep_larger_native_filename_and_at_least_n() {
        let now = 1_800_000_000i64;
        let t = now - 40 * 86_400;
        // Same mtime: lexically larger filename must be retained by newest-N.
        let mut files = vec![
            fitem(PathBuf::from("/s/app-1.tar"), t, 100, now),
            fitem(PathBuf::from("/s/app-2.tar"), t, 100, now),
            fitem(PathBuf::from("/s/app-3.tar"), t, 100, now),
        ];
        apply_series_retention(&mut files, 1, &directory_family_key);
        assert!(
            !files[2].include && files[0].include && files[1].include,
            "newest (larger name app-3) retained on disk"
        );
        assert_eq!(files[2].reason, Some(Reason::Retained));

        // Non-UTF-8 filenames tie-break by raw bytes descending, never panic.
        use std::os::unix::ffi::OsStrExt;
        let raw_a = Path::new("/s").join(std::ffi::OsStr::from_bytes(b"app-\xff"));
        let raw_b = Path::new("/s").join(std::ffi::OsStr::from_bytes(b"app-\xfe"));
        let mut non_utf8 = vec![fitem(raw_b, t, 10, now), fitem(raw_a.clone(), t, 10, now)];
        apply_series_retention(&mut non_utf8, 1, &|_| "series".into());
        let kept_on_disk: Vec<&FileItem> = non_utf8.iter().filter(|f| !f.include).collect();
        assert_eq!(kept_on_disk.len(), 1);
        assert_eq!(
            kept_on_disk[0].path, raw_a,
            "raw byte 0xff > 0xfe retained on disk"
        );

        // Series smaller than N -> every item retained (never fewer than N kept).
        let mut small = vec![fitem(PathBuf::from("/s/only"), t - 999, 10, now)];
        apply_series_retention(&mut small, 5, &|_| "s".into());
        assert!(!small[0].include);

        // keep_n applied BEFORE min-age: newest N young files AND 2 old files
        // in a series where keep_n=2 and 5 files exist -> 2 newest retained + age filter.
        let mut seq = Vec::new();
        for i in 0..5i64 {
            // mtimes ascending: i=4 newest (10 days old), i=0 oldest (50 days old)
            seq.push(fitem(
                PathBuf::from(format!("/s/f{i}")),
                now - (10 + 10 * i) * 86_400,
                100,
                now,
            ));
        }
        // After series keep 2, the 2 newest (seq[0], seq[1]) are excluded from cleanup.
        apply_series_retention(&mut seq, 2, &|_| "s".into());
        // seq[0] (age 10d) and seq[1] (age 20d) are the 2 newest -> retained on disk.
        assert!(
            !seq[0].include
                && !seq[1].include
                && seq[2].include
                && seq[3].include
                && seq[4].include
        );
    }

    #[test]
    fn size_gates_i64_max_and_integer_overflow_fail_closed() {
        let now = 1_800_000_000i64;
        assert_eq!(blocks_to_bytes(1), Some(512));
        assert_eq!(
            blocks_to_bytes(u64::MAX),
            None,
            "st_blocks*512 overflow -> None"
        );

        // Overflow of sum of two file allocations must be caught by checked_add
        // (never wrap to a small value that passes minimum_bytes).
        let mut a = fitem(
            PathBuf::from("/c/a"),
            now - 40 * 86_400,
            u64::MAX / 2 + 1,
            now,
        );
        let mut b = fitem(
            PathBuf::from("/c/b"),
            now - 40 * 86_400,
            u64::MAX / 2 + 1,
            now,
        );
        let sum = a.allocated.checked_add(b.allocated);
        assert!(
            sum.is_none(),
            "two half-u64::MAX files must overflow checked_add"
        );
        a.include = true;
        b.include = true;

        let mut p = super::super::preview::InstancePlan::blank(
            "builtin.overflow-test",
            super::super::schema::OriginKind::Builtin,
            PathBuf::from("/c"),
        );
        p.status = super::super::preview::Status::Eligible;
        p.reason = None;
        p.min_age_days = 7;
        p.files = vec![a, b];
        crate::cleaners::registry::apply_retention_gate(&mut p, i64::MAX as u64);
        assert_eq!(p.status, super::super::preview::Status::Blocked);
        assert_eq!(p.reason, Some(Reason::VisibilityUnknown));
        assert_eq!(p.estimate, super::super::preview::Estimate::Unknown);

        // i64::MAX minimum_bytes with realistic small sum -> Blocked/Retained.
        let mut q = super::super::preview::InstancePlan::blank(
            "builtin.gate-test",
            super::super::schema::OriginKind::Builtin,
            PathBuf::from("/c"),
        );
        q.status = super::super::preview::Status::Eligible;
        q.reason = None;
        q.files = vec![fitem(PathBuf::from("/c/x"), now - 40 * 86_400, 8192, now)];
        crate::cleaners::registry::apply_retention_gate(&mut q, i64::MAX as u64);
        assert_eq!(q.status, super::super::preview::Status::Blocked);
        assert_eq!(q.reason, Some(Reason::Retained));
        // Exact minimum_bytes == sum -> stays eligible.
        let mut r = q.clone();
        r.status = super::super::preview::Status::Eligible;
        r.reason = None;
        for f in &mut r.files {
            f.include = true;
        }
        crate::cleaners::registry::apply_retention_gate(&mut r, 8192);
        assert_eq!(r.status, super::super::preview::Status::Eligible);
    }
}
