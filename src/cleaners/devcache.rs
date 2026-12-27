//! Browser and remote-IDE caches on servers (C09 user-home file plans):
//! Chrome/Chromium disk caches under `~/.cache`, Firefox `cache2` folders
//! only (profiles in `~/.mozilla` and everything in `~/.config` stay
//! protected), old VS Code Server and Cursor server versions except the
//! newest, VS Code Server cached VSIX files and logs, and JetBrains caches.
//! Selective single-link file plans: anything a running process has open,
//! runs from or works in blocks its instance (path and inode checks).

use super::activity::ProcessTable;
use super::preview::{Estimate, InstancePlan, Reason, Status};
use super::providers::{fill_user_files, FilePolicy};
use super::registry::{self, Account};
use super::schema::CleanerDef;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

fn policy(provider: &str) -> FilePolicy {
    let mut p = FilePolicy {
        exts: Vec::new(),
        exclude_dirs: Vec::new(),
        report_only: false,
        estimate: Estimate::Allocated,
        max_depth: 8,
        series_keep: 0,
        whole_idle_days: 0,
        exclude_local_maven: false,
        exclude_credentials: true,
        enforce_never: true,
    };
    match provider {
        "firefox_cache2" => p.max_depth = 4,
        "ide_server_old" => p.max_depth = 24,
        // `~/.vscode-server/data` is app state for the general never list;
        // only its CachedExtensionVSIXs and logs folders are ever targeted.
        "vscode_server_data" => {
            p.enforce_never = false;
            p.max_depth = 6;
        }
        "jetbrains_cache" => p.max_depth = 16,
        _ => {}
    }
    p
}

fn real_dir_owned(p: &Path, uid: u32) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| {
        m.is_dir() && !m.file_type().is_symlink() && (m.uid() == uid || m.uid() == 0)
    })
}

fn child_dirs(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(p)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|c| {
                    std::fs::symlink_metadata(c)
                        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn mtime(p: &Path) -> i64 {
    std::fs::symlink_metadata(p)
        .map(|m| m.mtime())
        .unwrap_or(i64::MAX)
}

/// Version folders of a remote IDE server except the newest of each layout
/// (`bin/<commit>` and `cli/servers/<Stable|Insiders>-<commit>`): the newest
/// is the one a client starts next. A folder whose mtime is unreadable
/// counts as newest (kept).
pub fn old_server_versions(base: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for group in [base.join("bin"), base.join("cli/servers")] {
        let mut v = child_dirs(&group);
        if v.len() < 2 {
            continue;
        }
        v.sort_by(|a, b| mtime(b).cmp(&mtime(a)).then_with(|| b.cmp(a)));
        out.extend(v.into_iter().skip(1));
    }
    out
}

/// Exact cache targets of one account for a definition.
pub fn targets_for(def: &CleanerDef, home: &Path) -> Vec<PathBuf> {
    let Ok(base) = super::validate::join_rel(home, &def.detect.relative_path) else {
        return Vec::new();
    };
    match def.provider.as_str() {
        "browser_cache" => vec![base],
        "firefox_cache2" => child_dirs(&base)
            .into_iter()
            .map(|prof| prof.join("cache2"))
            .collect(),
        "ide_server_old" => old_server_versions(&base),
        "vscode_server_data" => vec![base.join("CachedExtensionVSIXs"), base.join("logs")],
        "jetbrains_cache" => child_dirs(&base),
        _ => Vec::new(),
    }
}

/// Never a browser profile, cookie, history or login store, whatever the
/// definition says (C12): only folders under `~/.cache` or the IDE server
/// folders qualify.
pub fn forbidden_target(t: &Path) -> bool {
    let s = t.to_string_lossy();
    s.contains("/.mozilla/")
        || s.ends_with("/.mozilla")
        || s.contains("/.config/")
        || s.contains("/.local/share/")
        || [
            "Cookies",
            "History",
            "Login Data",
            "places.sqlite",
            "cookies.sqlite",
        ]
        .iter()
        .any(|n| s.contains(n))
}

pub fn plan_with(
    def: &CleanerDef,
    accounts: &[Account],
    table: &ProcessTable,
    now: i64,
) -> Vec<InstancePlan> {
    let pol = policy(&def.provider);
    let mut plans = Vec::new();
    for a in accounts {
        for t in targets_for(def, &a.home) {
            if forbidden_target(&t) || !real_dir_owned(&t, a.uid) {
                continue;
            }
            let mut p = registry::base_instance_from_def(def, t.clone(), a.home.clone(), a.uid);
            fill_user_files(&mut p, def, &pol, &t, table, now);
            if def.provider == "ide_server_old" && p.status == Status::Eligible {
                p.manual_hint =
                    "an old server version; the newest stays and is downloaded again if needed"
                        .into();
            }
            plans.push(p);
        }
    }
    if plans.is_empty() {
        let mut p =
            registry::base_instance_from_def(def, PathBuf::from("/"), PathBuf::from("/"), 0);
        p.status = Status::Unavailable;
        p.reason = Some(Reason::MissingMarker);
        p.finalize_status();
        plans.push(p);
    }
    plans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaners::activity::ProcessRow;

    fn def_id(id: &str) -> CleanerDef {
        registry::builtin_defs()
            .unwrap()
            .into_iter()
            .find(|d| d.id == id)
            .unwrap()
    }

    fn write_at(p: &Path, age_days: i64, len: usize) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![b'x'; len]).unwrap();
        set_mtime(p, age_days);
    }

    fn set_mtime(p: &Path, age_days: i64) {
        let t = crate::util::now_secs() - age_days * 86_400;
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        let ts = [
            libc::timespec {
                tv_sec: t as _,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: t as _,
                tv_nsec: 0,
            },
        ];
        assert_eq!(
            unsafe {
                libc::utimensat(
                    libc::AT_FDCWD,
                    c.as_ptr(),
                    ts.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            },
            0
        );
    }

    fn home(tag: &str) -> (PathBuf, Account) {
        let h = std::env::temp_dir().join(format!("dux-devc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&h);
        std::fs::create_dir_all(&h).unwrap();
        let uid = std::fs::metadata(&h).unwrap().uid();
        (
            h.clone(),
            Account {
                name: "u".into(),
                uid,
                home: h,
            },
        )
    }

    #[test]
    fn firefox_cache2_only_profiles_never() {
        let (h, a) = home("ff");
        let prof = h.join(".cache/mozilla/firefox/abcd.default-release");
        write_at(&prof.join("cache2/entries/AAAA"), 30, 20 << 20);
        write_at(&prof.join("startupCache/x.bin"), 30, 1 << 20);
        write_at(
            &h.join(".mozilla/firefox/abcd.default-release/cookies.sqlite"),
            30,
            1 << 20,
        );
        write_at(
            &h.join(".mozilla/firefox/abcd.default-release/cache2/x"),
            30,
            1 << 20,
        );
        let def = def_id("builtin.firefox-cache");
        let plans = plan_with(
            &def,
            std::slice::from_ref(&a),
            &ProcessTable::default(),
            crate::util::now_secs(),
        );
        assert_eq!(plans.len(), 1);
        let p = &plans[0];
        assert_eq!(p.status, Status::Eligible, "{:?}", p.reason);
        assert!(p.target.ends_with("cache2"));
        assert!(p
            .files
            .iter()
            .all(|f| f.path.starts_with(prof.join("cache2"))));
        assert!(p
            .files
            .iter()
            .all(|f| !f.path.to_string_lossy().contains("/.mozilla/")));
        // Firefox running for that user blocks.
        let busy = ProcessTable {
            rows: vec![ProcessRow::test_row(3, a.uid, "firefox")],
            ..Default::default()
        };
        let b = plan_with(
            &def,
            std::slice::from_ref(&a),
            &busy,
            crate::util::now_secs(),
        );
        assert_eq!(b[0].status, Status::Blocked);
        assert!(forbidden_target(&h.join(".mozilla/firefox/x/cache2")));
        assert!(forbidden_target(&h.join(".config/google-chrome/Default")));
        assert!(!forbidden_target(&h.join(".cache/google-chrome")));
        std::fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn chrome_cache_and_open_file_blocks() {
        let (h, a) = home("chr");
        let f = h.join(".cache/google-chrome/Default/Cache/Cache_Data/f_000001");
        write_at(&f, 10, 20 << 20);
        write_at(
            &h.join(".cache/google-chrome/Default/Cache/Cache_Data/index"),
            1,
            4096,
        );
        let def = def_id("builtin.chrome-cache");
        let now = crate::util::now_secs();
        let p = &plan_with(
            &def,
            std::slice::from_ref(&a),
            &ProcessTable::default(),
            now,
        )[0];
        assert_eq!(p.status, Status::Eligible);
        assert_eq!(p.eligible_files(), 1, "index is younger than 7 days");
        let mut row = ProcessRow::test_row(4, a.uid, "cat");
        row.fd_targets.push(f.clone());
        let t = ProcessTable {
            rows: vec![row],
            ..Default::default()
        };
        assert_eq!(
            plan_with(&def, std::slice::from_ref(&a), &t, now)[0].status,
            Status::Blocked
        );
        // Chromium def on the same home: nothing there.
        let c = plan_with(
            &def_id("builtin.chromium-cache"),
            std::slice::from_ref(&a),
            &ProcessTable::default(),
            now,
        );
        assert_eq!(c[0].status, Status::Unavailable);
        std::fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn vscode_server_old_versions_keep_newest_and_in_use() {
        let (h, a) = home("vsc");
        let base = h.join(".vscode-server");
        let old = base.join("bin/1111111111111111111111111111111111111111");
        let mid = base.join("bin/2222222222222222222222222222222222222222");
        let new = base.join("bin/3333333333333333333333333333333333333333");
        write_at(&old.join("node"), 60, 2 << 20);
        write_at(&mid.join("node"), 40, 2 << 20);
        write_at(&new.join("node"), 1, 2 << 20);
        set_mtime(&old, 60);
        set_mtime(&mid, 40);
        set_mtime(&new, 1);
        write_at(
            &base.join("data/CachedExtensionVSIXs/ms-python.python-2024.1.0"),
            20,
            2 << 20,
        );
        write_at(
            &base.join("data/logs/20240101T000000/remoteagent.log"),
            20,
            2 << 20,
        );
        write_at(&base.join("data/User/settings.json"), 20, 100);
        let olds = old_server_versions(&base);
        assert_eq!(olds, vec![mid.clone(), old.clone()]);
        let def = def_id("builtin.vscode-server-old");
        let now = crate::util::now_secs();
        // A server still running from the middle version keeps it.
        let mut row = ProcessRow::test_row(7, a.uid, "node");
        row.exe = Some(mid.join("node"));
        let t = ProcessTable {
            rows: vec![row],
            ..Default::default()
        };
        let plans = plan_with(&def, std::slice::from_ref(&a), &t, now);
        assert_eq!(plans.len(), 2);
        let pm = plans.iter().find(|p| p.target == mid).unwrap();
        let po = plans.iter().find(|p| p.target == old).unwrap();
        assert_eq!(pm.status, Status::Blocked);
        assert_eq!(po.status, Status::Eligible, "{:?}", po.reason);
        assert!(plans.iter().all(|p| p.target != new));

        let data = plan_with(
            &def_id("builtin.vscode-server-cache"),
            std::slice::from_ref(&a),
            &ProcessTable::default(),
            now,
        );
        assert_eq!(data.len(), 2);
        assert!(data.iter().all(|p| p.status == Status::Eligible));
        assert!(data
            .iter()
            .flat_map(|p| p.files.iter())
            .all(|f| !f.path.to_string_lossy().contains("/data/User/")));
        std::fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn jetbrains_per_product_aged() {
        let (h, a) = home("jb");
        write_at(
            &h.join(".cache/JetBrains/IntelliJIdea2022.3/caches/big.dat"),
            90,
            20 << 20,
        );
        write_at(
            &h.join(".cache/JetBrains/IntelliJIdea2024.2/caches/big.dat"),
            2,
            20 << 20,
        );
        let def = def_id("builtin.jetbrains-cache");
        let plans = plan_with(
            &def,
            std::slice::from_ref(&a),
            &ProcessTable::default(),
            crate::util::now_secs(),
        );
        assert_eq!(plans.len(), 2);
        let old = plans
            .iter()
            .find(|p| p.target.ends_with("IntelliJIdea2022.3"))
            .unwrap();
        let cur = plans
            .iter()
            .find(|p| p.target.ends_with("IntelliJIdea2024.2"))
            .unwrap();
        assert_eq!(old.status, Status::Eligible);
        assert_eq!(cur.status, Status::Blocked);
        std::fs::remove_dir_all(&h).unwrap();
    }
}
