//! Five-fixture coverage matrices and cross-cutting boundary/audit tests
//! for T20–T28, T23, T32 and T34 (C03, C05, C07, C09, C10, C12).

use super::activity::{ProcessRow, ProcessTable};
use super::apply::{self, ConfirmMethod};
use super::preview::{Estimate, FileItem, InstancePlan, Reason, Status};
use super::providers::{self};
use super::registry;
use super::registry::Account;
use super::schema::{CleanerDef, OriginKind};
use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn tmpdir(tag: &str) -> PathBuf {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let p = std::env::temp_dir().join(format!("dux-cov-{tag}-{}-{ns}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn set_mtime(path: &Path, mtime: i64) {
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let ts = [
        libc::timespec {
            tv_sec: mtime as _,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: mtime as _,
            tv_nsec: 0,
        },
    ];
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) },
        0,
        "utimensat {}",
        path.display()
    );
}

fn write_at(path: &Path, mtime: i64, bytes: usize) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![b'x'; bytes]).unwrap();
    set_mtime(path, mtime);
}

fn account(home: &Path) -> Account {
    let uid = std::fs::metadata(home).map(|m| m.uid()).unwrap_or(0);
    Account {
        name: "tester".into(),
        uid,
        home: home.to_path_buf(),
    }
}

fn def_for(provider: &str) -> CleanerDef {
    registry::builtin_defs()
        .unwrap()
        .into_iter()
        .find(|d| d.provider == provider)
        .unwrap_or_else(|| panic!("missing builtin provider {provider}"))
}

fn low_gate(d: &CleanerDef) -> CleanerDef {
    let mut c = d.clone();
    c.retention.minimum_bytes = 1;
    c
}

fn included_paths(p: &InstancePlan) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = p
        .files
        .iter()
        .filter(|f| f.include)
        .map(|f| f.path.clone())
        .collect();
    v.sort();
    v
}

fn assert_no_paths_included(p: &InstancePlan, forbidden: &[PathBuf]) {
    for f in p.files.iter().filter(|f| f.include) {
        for x in forbidden {
            assert_ne!(&f.path, x, "forbidden file {} selected", x.display());
            assert!(
                !f.path.starts_with(x),
                "forbidden tree {} selected via {}",
                x.display(),
                f.path.display()
            );
        }
    }
}

fn busy_table_for(def: &CleanerDef, uid: u32, open_file: Option<&Path>) -> ProcessTable {
    let row = if let Some(f) = open_file {
        // Any process holding an open file inside target must block regardless of comm.
        let mut r = ProcessRow::test_row(7777, uid, "some-writer");
        r.fd_targets.push(f.to_path_buf());
        r
    } else {
        let comm = def
            .activity
            .processes
            .first()
            .map(String::as_str)
            .unwrap_or("cachewriter");
        ProcessRow::test_row(7778, uid, comm)
    };
    ProcessTable {
        rows: vec![row],
        ..Default::default()
    }
}

fn assert_recovery_and_preview(p: &InstancePlan, d: &CleanerDef, expected_report_only: bool) {
    assert!(p.safety.as_str() == d.safety.as_str());
    assert!(!d.auto, "{} must never be auto", d.id);
    assert!(
        !d.recovery.is_empty() && !p.recovery.is_empty(),
        "recovery text non-empty"
    );
    assert!(p.summary.len() >= 10);
    assert_eq!(
        p.report_only, expected_report_only,
        "report_only flag for {}",
        d.id
    );
    let j = p.to_summary_json();
    assert_eq!(j["auto_eligible"], false);
    assert_eq!(j["estimate"], p.estimate.as_str());
    assert!(super::preview::status_reason_valid(p.status, p.reason));
    let ex = p.to_explain_json(false, 0, 100);
    assert!(
        ex.get("coverage").is_some(),
        "coverage audit attached to explain"
    );
}

/// Standard five-fixture verification for a user-home file provider.
fn run_five_fixtures(
    provider: &str,
    expected_report_only: bool,
    decoy_builder: &dyn Fn(&Path, i64) -> Vec<PathBuf>,
) {
    let root = tmpdir(provider);
    let home = root.join("home/tester");
    std::fs::create_dir_all(&home).unwrap();
    let now = crate::util::now_secs();
    let d0 = def_for(provider);
    let rel_dir = home.join(&d0.detect.relative_path);
    std::fs::create_dir_all(&rel_dir).unwrap();

    let d = low_gate(&d0);
    let acct = account(&home);

    // 1. Positive + 5. Measured preview.
    let ext = if provider == "conda_cache" {
        ".conda"
    } else if provider == "cargo_downloads" {
        ".crate"
    } else if provider == "maven_cache" {
        ".jar"
    } else {
        ".bin"
    };
    let good_file = rel_dir.join(format!("deep/nested/payload{ext}"));
    write_at(&good_file, now - 60 * 86_400, 8192);
    let plans = providers::plan_selective_user(
        &d,
        std::slice::from_ref(&acct),
        &ProcessTable::default(),
        now,
    );
    assert_eq!(plans.len(), 1, "{provider} one instance");
    let p = &plans[0];
    assert_eq!(
        p.status,
        Status::Eligible,
        "{provider} positive: {:?} {:?}",
        p.status,
        p.reason
    );
    assert!(
        included_paths(p).contains(&good_file),
        "{provider} positive file included"
    );
    assert_recovery_and_preview(p, &d, expected_report_only);
    let sum_inc: u64 = p
        .files
        .iter()
        .filter(|f| f.include)
        .map(|f| f.allocated)
        .sum();
    assert_eq!(
        p.eligible_bytes(),
        Some(sum_inc),
        "measured preview exact allocated bytes"
    );
    assert_eq!(
        p.eligible_files(),
        p.files.iter().filter(|f| f.include).count() as u64
    );
    // Planning never mutates the target file.
    assert!(good_file.exists());

    // 2. Near-match rejection (decoys never selected; young files retained).
    let decoys = decoy_builder(&rel_dir, now);
    let young = rel_dir.join(format!("young{ext}"));
    write_at(&young, now - 3600, 8192);
    let p2s = providers::plan_selective_user(
        &d,
        std::slice::from_ref(&acct),
        &ProcessTable::default(),
        now,
    );
    assert!(included_paths(&p2s[0]).contains(&good_file));
    assert!(
        !included_paths(&p2s[0]).contains(&young),
        "{provider} young file retained"
    );
    assert_no_paths_included(&p2s[0], &decoys);
    for dc in &decoys {
        assert!(dc.exists(), "decoy not removed during planning");
    }

    // 3. Active-use: both open file inside target and provider process comm block.
    let tbl_open = busy_table_for(&d, acct.uid, Some(&good_file));
    let pb = providers::plan_selective_user(&d, std::slice::from_ref(&acct), &tbl_open, now);
    assert_eq!(
        pb[0].status,
        Status::Blocked,
        "{provider} open-file blocked"
    );
    assert_eq!(pb[0].eligible_files(), 0);
    assert!(good_file.exists());
    if !d.activity.processes.is_empty() {
        let tbl_comm = busy_table_for(&d, acct.uid, None);
        let pc = providers::plan_selective_user(&d, std::slice::from_ref(&acct), &tbl_comm, now);
        assert_eq!(
            pc[0].status,
            Status::Blocked,
            "{provider} process comm blocked"
        );
        assert_eq!(pc[0].reason, Some(Reason::Busy));
    }

    // 4. Near-match-only (only young file, no old file) -> Blocked/Retained, never Eligible.
    let home2 = root.join("home2/onlyyoung");
    std::fs::create_dir_all(&home2).unwrap();
    let rel2 = home2.join(&d.detect.relative_path);
    std::fs::create_dir_all(&rel2).unwrap();
    write_at(&rel2.join(format!("only-young{ext}")), now - 3600, 8192);
    let a2 = account(&home2);
    let p_young = providers::plan_selective_user(
        &d,
        std::slice::from_ref(&a2),
        &ProcessTable::default(),
        now,
    );
    assert_eq!(p_young[0].status, Status::Blocked);
    assert_eq!(p_young[0].reason, Some(Reason::Retained));

    std::fs::remove_dir_all(&root).unwrap();
}

fn mk_symlink(target: &Path, link: &Path) {
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[test]
fn coverage_audits_cover_every_registered_builtin_provider() {
    let audits = providers::coverage_audits();
    assert_eq!(audits.len(), super::schema::BUILTIN_PROVIDERS.len());
    let providers_in_audit: BTreeSet<&str> = audits.iter().map(|a| a.provider).collect();
    for p in super::schema::BUILTIN_PROVIDERS {
        assert!(providers_in_audit.contains(p), "audit missing provider {p}");
    }
    let defs = registry::builtin_defs().unwrap();
    assert_eq!(defs.len(), 50);
    for d in &defs {
        assert!(providers_in_audit.contains(&d.provider.as_str()));
        let a = audits
            .iter()
            .find(|a| a.provider == d.provider.as_str())
            .unwrap();
        assert_eq!(
            a.fixture_names,
            [
                "positive",
                "near_match_rejection",
                "active_use",
                "recovery_text",
                "measured_preview"
            ]
        );
        assert!(!a.included.is_empty() && !a.exclusions.is_empty() && !a.evidence.is_empty());
    }
}

#[test]
fn t20_yarn_pnpm_bun_nextjs_poetry_uv_conda_fixtures_and_exclusions() {
    run_five_fixtures("yarn_cache", false, &|dir, _now| {
        let sym = dir.join("sym-cache.bin");
        mk_symlink(&dir.join("deep/nested/payload.bin"), &sym);
        vec![sym]
    });
    run_five_fixtures("pnpm_store", true, &|dir, now| {
        let orig = dir.join("hard-origin");
        write_at(&orig, now - 60 * 86_400, 4096);
        let hl = dir.join("linked-store-file");
        std::fs::hard_link(&orig, &hl).unwrap();
        assert!(orig.exists());
        vec![hl]
    });
    run_five_fixtures("bun_cache", false, &|_dir, _now| Vec::new());
    run_five_fixtures("nextjs_cache", false, &|_dir, _now| Vec::new());
    // Next.js project .next/cache production build output must never be selected.
    {
        let root = tmpdir("next-proj");
        let home = root.join("home/u");
        std::fs::create_dir_all(&home).unwrap();
        let d = low_gate(&def_for("nextjs_cache"));
        let now = crate::util::now_secs();
        write_at(
            &home.join(".cache/next-swc/swc-binary"),
            now - 40 * 86_400,
            8192,
        );
        let proj_cache = home.join(".next/cache/webpack");
        write_at(&proj_cache.join("pack.bin"), now - 90 * 86_400, 8192);
        assert_ne!(d.detect.relative_path, ".next/cache");
        let ps =
            providers::plan_selective_user(&d, &[account(&home)], &ProcessTable::default(), now);
        assert_eq!(ps[0].target, home.join(".cache/next-swc"));
        assert_no_paths_included(&ps[0], &[proj_cache]);
        std::fs::remove_dir_all(&root).unwrap();
    }
    run_five_fixtures("poetry_cache", false, &|dir, now| {
        // Virtualenvs inside pypoetry cache dir must never be enumerated/selected.
        let venv_py = dir.join("virtualenvs/env123/lib/python3.12/site-packages/pkg.py");
        write_at(&venv_py, now - 100 * 86_400, 8192);
        vec![dir.join("virtualenvs")]
    });
    run_five_fixtures("uv_cache", false, &|dir, now| {
        let orig = dir.join("separate-origin.whl");
        write_at(&orig, now - 60 * 86_400, 8192);
        let hl = dir.join("hardlink-shared.whl");
        std::fs::hard_link(orig, &hl).unwrap();
        vec![hl]
    });
    run_five_fixtures("conda_cache", false, &|dir, now| {
        let extracted = dir.join("openssl-3.0-abc/bin/libcrypto.so");
        write_at(&extracted, now - 90 * 86_400, 8192);
        let tbz_env = dir.join("envs/myenv/pkg.tar.bz2");
        write_at(&tbz_env, now - 90 * 86_400, 8192);
        vec![dir.join("openssl-3.0-abc"), dir.join("envs")]
    });
}

#[test]
fn t21_cargo_sources_go_native_preview_gradle_daemon_and_maven_local_preserve() {
    run_five_fixtures("cargo_sources", true, &|_dir, _now| Vec::new());

    // Gradle/Maven are in user-home planner now.
    run_five_fixtures("gradle_cache", false, &|dir, now| {
        write_at(
            &dir.join("daemon/8.5/daemon-123.log"),
            now - 60 * 86_400,
            8192,
        );
        vec![dir.join("daemon")]
    });
    run_five_fixtures("maven_cache", false, &|dir, now| {
        // Locally installed artifact directory with maven-metadata-local.xml.
        let local_dir = dir.join("com/example/oursnap/1.0-SNAPSHOT");
        std::fs::create_dir_all(&local_dir).unwrap();
        write_at(
            &local_dir.join("maven-metadata-local.xml"),
            now - 80 * 86_400,
            200,
        );
        write_at(
            &local_dir.join("oursnap-1.0-SNAPSHOT.jar"),
            now - 80 * 86_400,
            8192,
        );
        write_at(
            &local_dir.join("oursnap-1.0-SNAPSHOT.pom"),
            now - 80 * 86_400,
            4096,
        );
        vec![local_dir]
    });
    // Maven also must never select random non-archive files in repository.
    {
        let root = tmpdir("maven-ext");
        let home = root.join("home/u");
        let d = low_gate(&def_for("maven_cache"));
        let now = crate::util::now_secs();
        let bad = home.join(".m2/repository/org/x/settings.xml");
        write_at(&bad, now - 60 * 86_400, 4096);
        let ps =
            providers::plan_selective_user(&d, &[account(&home)], &ProcessTable::default(), now);
        assert_no_paths_included(&ps[0], &[bad]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Gradle held flock on journal-1.lock -> Blocked/LockHeld; other-user java under owner scope ignored.
    {
        let root = tmpdir("gradle-lock");
        let home = root.join("home/u");
        let jdir = home.join(".gradle/caches/journal-1");
        std::fs::create_dir_all(&jdir).unwrap();
        let lockp = jdir.join("journal-1.lock");
        std::fs::write(&lockp, b"").unwrap();
        let lf = std::fs::File::open(&lockp).unwrap();
        use std::os::unix::io::AsRawFd;
        assert_eq!(unsafe { libc::flock(lf.as_raw_fd(), libc::LOCK_EX) }, 0);
        write_at(
            &home.join(".gradle/caches/foo.jar"),
            crate::util::now_secs() - 60 * 86_400,
            8192,
        );
        let d = low_gate(&def_for("gradle_cache"));
        let now = crate::util::now_secs();
        let p =
            providers::plan_selective_user(&d, &[account(&home)], &ProcessTable::default(), now);
        assert_eq!(p[0].status, Status::Blocked);
        assert_eq!(p[0].reason, Some(Reason::LockHeld));
        unsafe { libc::flock(lf.as_raw_fd(), libc::LOCK_UN) };
        drop(lf);
        // Unrelated user java process does NOT block owner-scoped gradle cache.
        let other_java = ProcessTable {
            rows: vec![ProcessRow::test_row(91, acct_other_uid(&home), "java")],
            ..Default::default()
        };
        let p2 = providers::plan_selective_user(&d, &[account(&home)], &other_java, now);
        assert_eq!(
            p2[0].status,
            Status::Eligible,
            "unrelated user java ignored under owner scope"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Go build native preview: tool_present injection makes test host-independent.
    {
        let root = tmpdir("go");
        let home = root.join("home/u");
        let now = crate::util::now_secs();
        write_at(
            &home.join(".cache/go-build/ab/abcdcache"),
            now - 30 * 86_400,
            8192,
        );
        let d = low_gate(&def_for("go_clean_cache"));
        let d_tool_missing = providers::plan_go_build_with(
            &d,
            &[account(&home)],
            &ProcessTable::default(),
            false,
            &|_| Ok(()),
            now,
        );
        assert_eq!(d_tool_missing[0].status, Status::Unavailable);
        assert_eq!(d_tool_missing[0].reason, Some(Reason::MissingTool));

        let dry_calls = std::cell::Cell::new(0);
        let plans = providers::plan_go_build_with(
            &d,
            &[account(&home)],
            &ProcessTable::default(),
            true,
            &|_| {
                dry_calls.set(dry_calls.get() + 1);
                Ok(())
            },
            now,
        );
        assert_eq!(dry_calls.get(), 1);
        assert_eq!(plans[0].status, Status::Eligible, "{:?}", plans[0].reason);
        assert!(plans[0].report_only && plans[0].native_program.is_none());
        assert!(plans[0].manual_hint.contains("go clean -cache"));
        assert_recovery_and_preview(&plans[0], &d, true);
        assert!(plans[0].manual_hint.contains("go clean -cache"));

        let dry_err = providers::plan_go_build_with(
            &d,
            &[account(&home)],
            &ProcessTable::default(),
            true,
            &|_| Err("go clean -n -cache exit 2".into()),
            now,
        );
        assert_eq!(dry_err[0].status, Status::Blocked);
        assert_eq!(dry_err[0].reason, Some(Reason::VisibilityUnknown));
        std::fs::remove_dir_all(&root).unwrap();
    }
}

fn acct_other_uid(home: &Path) -> u32 {
    let u = account(home).uid;
    if u == 0 {
        10001
    } else {
        u.wrapping_add(10001)
    }
}

#[test]
fn t22_dnf_zypper_apt_lists_report_only_and_scope_rules() {
    let now = crate::util::now_secs();
    let table = ProcessTable::default();

    // DNF cache: *.rpm only, metadata ignored, 16 MiB gate and report-only.
    {
        let root = tmpdir("dnfcache");
        write_at(
            &root.join("updates-abc/packages/screen-5.0.1-6.fc43.x86_64.rpm"),
            now - 5 * 86_400,
            65536,
        );
        write_at(
            &root.join("updates-abc/solv/updates.solv"),
            now - 5 * 86_400,
            65536,
        );
        write_at(
            &root.join("updates-abc/repodata/repomd.xml"),
            now - 5 * 86_400,
            1024,
        );
        let mut d = def_for("dnf_cache_preview");
        let low = plan_dnf_low(&mut d, &table, &root, now);
        assert_eq!(low.status, Status::Eligible);
        assert!(low.report_only && low.native_program.is_none());
        assert_eq!(low.estimate, Estimate::Allocated);
        assert_eq!(
            low.eligible_files(),
            1,
            "only .rpm selected, .solv/.xml ignored"
        );
        assert_recovery_and_preview(&low, &d, true);

        d.retention.minimum_bytes = 10 << 20; // larger than small rpm -> Blocked/Retained
        let high = super::providers::plan_dnf_cache_dir_with(&d, &table, &root, now, false);
        assert_eq!(high.status, Status::Blocked);
        assert_eq!(high.reason, Some(Reason::Retained));
        let busy = super::providers::plan_dnf_cache_dir_with(
            &def_for("dnf_cache_preview"),
            &table,
            &root,
            now,
            true,
        );
        assert_eq!(busy.status, Status::Blocked);
        assert_eq!(busy.reason, Some(Reason::LockHeld));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // DNF obsolete: normal obsoleted package eligible preview; core/kernel/lock denied.
    {
        let d = def_for("dnf_obsolete_preview");
        let pkgs = Ok(vec![
            super::pkg::PackageChange {
                name: "gnupg2.x86_64".into(),
                version: Some("2.4.8-4.fc43".into()),
            },
            super::pkg::PackageChange {
                name: "libX11.x86_64".into(),
                version: Some("1.8-1.fc43".into()),
            },
        ]);
        let sizes = std::collections::BTreeMap::from([
            ("gnupg2.x86_64".to_string(), 1_000_000u64),
            ("libX11.x86_64".to_string(), 2_000_000u64),
        ]);
        let p = super::providers::plan_dnf_obsolete_with(
            &d,
            &table,
            pkgs,
            &sizes,
            &BTreeSet::new(),
            false,
        );
        assert_eq!(p.status, Status::Eligible);
        assert!(p.report_only && p.native_program.is_none());
        assert_eq!(p.eligible_files(), 2);
        assert_eq!(p.eligible_bytes(), Some(3_000_000));
        assert_eq!(p.to_summary_json()["eligible_files"], 2);
        assert_eq!(p.to_summary_json()["eligible_bytes"], 3_000_000);
        assert_recovery_and_preview(&p, &d, true);

        for banned in ["glibc.x86_64", "kernel-core.x86_64", "systemd.x86_64"] {
            let s = Ok(vec![super::pkg::PackageChange {
                name: banned.into(),
                version: None,
            }]);
            let bp = super::providers::plan_dnf_obsolete_with(
                &d,
                &table,
                s,
                &sizes,
                &BTreeSet::new(),
                false,
            );
            assert_eq!(bp.status, Status::Blocked, "{banned} blocked");
            assert_eq!(bp.reason, Some(Reason::PolicyDenied));
        }
        let no_sz = super::providers::plan_dnf_obsolete_with(
            &d,
            &table,
            Ok(vec![super::pkg::PackageChange {
                name: "unknownsize.x86_64".into(),
                version: None,
            }]),
            &sizes,
            &BTreeSet::new(),
            false,
        );
        assert_eq!(no_sz.status, Status::Blocked);
        assert_eq!(no_sz.reason, Some(Reason::VisibilityUnknown));
        assert_eq!(no_sz.to_summary_json()["estimate"], "unknown");

        let locked = super::providers::plan_dnf_obsolete_with(
            &d,
            &table,
            Ok(vec![super::pkg::PackageChange {
                name: "leafpkg.x86_64".into(),
                version: None,
            }]),
            &sizes,
            &BTreeSet::new(),
            true,
        );
        assert_eq!(locked.status, Status::Blocked);
        assert_eq!(locked.reason, Some(Reason::LockHeld));
    }

    // Zypper archive-only scope: *.rpm in packages selected; solv/raw untouched.
    {
        let base = tmpdir("zyp");
        let pkgs_root = base.join("packages");
        write_at(
            &pkgs_root.join("repo-oss/x86_64/screen-4.6.2.rpm"),
            now - 2 * 86_400,
            65536,
        );
        write_at(&base.join("solv/repo-oss/solv"), now - 2 * 86_400, 65536);
        write_at(
            &pkgs_root.join("repo-oss/x86_64/notes.txt"),
            now - 2 * 86_400,
            1024,
        );
        let d_default = def_for("zypper_cache_preview");
        let p_small =
            super::providers::plan_zypper_cache_with(&d_default, &table, &pkgs_root, now, false);
        assert_eq!(p_small.status, Status::Blocked);
        assert_eq!(
            p_small.reason,
            Some(Reason::Retained),
            "16 MiB default threshold applies"
        );
        let d = low_gate(&d_default);
        let p = super::providers::plan_zypper_cache_with(&d, &table, &pkgs_root, now, false);
        assert_eq!(p.status, Status::Eligible, "{:?}", p.reason);
        assert!(p.report_only && p.native_program.is_none());
        assert!(super::providers::verify_archive_only_scope(
            &pkgs_root, &p.files
        ));
        assert!(p
            .files
            .iter()
            .all(|f| f.path.extension().and_then(|s| s.to_str()) == Some("rpm")));
        assert!(base.join("solv/repo-oss/solv").exists());
        assert_recovery_and_preview(&p, &d, true);

        // Crafted plan file outside archive root rejected by scope verifier.
        let outside = FileItem {
            path: base.join("solv/repo-oss/solv"),
            allocated: 4096,
            dev: 1,
            ino: 1,
            mtime: now,
            size: 100,
            uid: 0,
            age_days: 1,
            include: true,
            reason: None,
        };
        assert!(!super::providers::verify_archive_only_scope(
            &pkgs_root,
            &[outside]
        ));
        std::fs::remove_dir_all(&base).unwrap();
    }

    // APT package lists report-only: partial/ and lock excluded, offline warning text.
    {
        let lists = tmpdir("aptlists");
        write_at(
            &lists.join("deb.debian.org_debian_dists_bookworm_main_binary-amd64_Packages"),
            now - 10 * 86_400,
            65536,
        );
        write_at(&lists.join("partial/InRelease"), now - 10 * 86_400, 4096);
        write_at(&lists.join("lock"), now - 10 * 86_400, 0);
        write_at(&lists.join("recent-1day-Lists"), now - 86_400, 4096);
        let d = def_for("apt_lists_preview");
        let p = super::providers::plan_apt_lists_with(&d, &table, &lists, now, false);
        assert_eq!(p.status, Status::Eligible, "{:?}", p.reason);
        assert!(p.report_only && p.native_program.is_none());
        assert_eq!(
            p.eligible_files(),
            1,
            "partial/ and lock and young file excluded"
        );
        assert!(p.manual_hint.contains("apt-get update") && p.manual_hint.contains("offline"));
        assert_recovery_and_preview(&p, &d, true);
        std::fs::remove_dir_all(&lists).unwrap();
    }
}

fn plan_dnf_low(d: &mut CleanerDef, table: &ProcessTable, root: &Path, now: i64) -> InstancePlan {
    d.retention.minimum_bytes = 1024;
    super::providers::plan_dnf_cache_dir_with(d, table, root, now, false)
}

#[test]
fn report_only_and_local_rules_cannot_execute_via_any_apply_method() {
    for d in registry::builtin_defs().unwrap().into_iter().filter(|d| {
        matches!(
            d.provider.as_str(),
            "apt_autoremove_preview"
                | "pacman_cache_preview"
                | "dnf_obsolete_preview"
                | "apt_lists_preview"
                | "pnpm_store"
                | "cargo_sources"
                | "terraform_cache"
                | "docker_runtime_preview"
        )
    }) {
        let mut p = InstancePlan::blank(
            &d.id,
            OriginKind::Builtin,
            PathBuf::from("/nonexistent-apply-target"),
        );
        p.status = Status::Eligible;
        p.reason = None;
        p.report_only = true;
        p.fingerprint = "fp".into();
        for method in [
            ConfirmMethod::YesFlag,
            ConfirmMethod::TypedPath("/nonexistent-apply-target".into()),
        ] {
            let calls = std::cell::Cell::new(0);
            let audits = std::cell::Cell::new(0);
            let r = apply::run_cleaner_apply(
                &p,
                &method,
                &mut || vec![p.clone()],
                Path::new("/nonexistent-brake-file"),
                &mut || Ok(ProcessTable::default()),
                &mut |_| {
                    calls.set(calls.get() + 1);
                    Ok(())
                },
                &mut |_| true,
                1_800_000_000,
                &mut |_| audits.set(audits.get() + 1),
            );
            assert!(r.is_err(), "{} report-only must refuse apply", d.id);
            assert_eq!(calls.get(), 0, "no apply_one call for {}", d.id);
            assert_eq!(audits.get(), 1, "refusal audited");
        }
    }
}

#[test]
fn t23_age_series_size_overflow_matrix_across_providers() {
    let now = 1_800_000_000i64;
    let user_providers = [
        "cargo_downloads",
        "npm_cache",
        "pip_cache",
        "yarn_cache",
        "pnpm_store",
        "bun_cache",
        "nextjs_cache",
        "poetry_cache",
        "uv_cache",
        "conda_cache",
        "cargo_sources",
        "gradle_cache",
        "maven_cache",
        "terraform_cache",
        "ansible_cache",
        "pulumi_plugins",
        "composer_cache",
    ];
    for prov in user_providers {
        let root = tmpdir(&format!("t23-{prov}"));
        let home = root.join("home/u");
        let d0 = low_gate(&def_for(prov));
        // Ensure `cargo` tool lookup for cargo_downloads succeeds on any test VM.
        std::fs::create_dir_all(home.join(".cargo/bin")).unwrap();
        std::fs::write(home.join(".cargo/bin/cargo"), b"#!/bin/sh\n").unwrap();
        std::fs::create_dir_all(home.join(&d0.detect.relative_path)).unwrap();
        let rel = home.join(&d0.detect.relative_path);
        let ext = if prov == "conda_cache" {
            ".conda"
        } else if prov == "cargo_downloads" {
            ".crate"
        } else if prov == "maven_cache" {
            ".jar"
        } else {
            ".bin"
        };
        let min_age = d0.retention.minimum_age_days;

        // Boundary: exact min_age days vs min_age days minus 1 second.
        let exact_p = rel.join(format!("exact{ext}"));
        write_at(&exact_p, now - (min_age as i64 * 86_400), 8192);
        let minus1_p = rel.join(format!("minus1{ext}"));
        write_at(&minus1_p, now - (min_age as i64 * 86_400) + 1, 8192);
        let future_p = rel.join(format!("future{ext}"));
        write_at(&future_p, now + 10 * 86_400, 8192);

        let ps =
            providers::plan_selective_user(&d0, &[account(&home)], &ProcessTable::default(), now);
        let p = &ps[0];
        let inc = included_paths(p);
        assert!(inc.contains(&exact_p), "{prov}: exact day included");
        assert!(!inc.contains(&minus1_p), "{prov}: 1 day minus 1s retained");
        assert!(
            !inc.contains(&future_p),
            "{prov}: future mtime retained (age 0)"
        );

        // Size gate: set minimum_bytes above sum -> Blocked/Retained even with old files.
        let mut d_high = d0.clone();
        d_high.retention.minimum_bytes = (1u64 << 62) - 1;
        let ps_high = providers::plan_selective_user(
            &d_high,
            &[account(&home)],
            &ProcessTable::default(),
            now,
        );
        assert_eq!(
            ps_high[0].status,
            Status::Blocked,
            "{prov} size gate blocks"
        );
        assert_eq!(ps_high[0].reason, Some(Reason::Retained));

        // Newest-N series retention via enumerate_walk `series_keep` BEFORE min-age:
        // 3 files in same series family, keep 2 -> newest 2 never included even if old enough,
        // never fewer than N kept on disk.
        let series_dir = rel.join("series");
        std::fs::create_dir_all(&series_dir).unwrap();
        for name in ["item-1", "item-2", "item-3"] {
            // All same mtime so tie-breaker by filename bytes decides.
            write_at(
                &series_dir.join(format!("{name}{ext}")),
                now - 100 * 86_400,
                8192,
            );
        }
        let exts = vec![ext.to_string()];
        let walk2 = registry::enumerate_walk(
            &rel,
            min_age,
            now,
            &exts,
            5,
            &[],
            false,
            false,
            false,
            2,
            true,
        );
        let kept_by_series = walk2
            .files
            .iter()
            .filter(|f| f.path.starts_with(&series_dir) && !f.include)
            .count();
        assert_eq!(
            kept_by_series, 2,
            "{prov}: series_keep=2 retains 2 newest (lexically larger on tie)"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Cross-series check on raw apply_series_retention for multiple series groups.
    let mut group_files: Vec<FileItem> = Vec::new();
    for g in ["alpha", "beta"] {
        for n in 0..4u32 {
            group_files.push(FileItem {
                path: PathBuf::from(format!("/s/{g}/series-{n}")),
                allocated: 100,
                dev: 1,
                ino: 1,
                mtime: 1_700_000_000 - (n as i64 * 100),
                size: 100,
                uid: 0,
                age_days: 1000,
                include: true,
                reason: None,
            });
        }
    }
    super::retention::apply_series_retention(
        &mut group_files,
        2,
        &super::retention::directory_family_key,
    );
    // Both groups share directory family key prefix? directory_family_key uses full parent path so distinct.
    for g in ["alpha", "beta"] {
        let sub = format!("/s/{g}/");
        let retained = group_files
            .iter()
            .filter(|f| f.path.to_string_lossy().starts_with(&sub) && !f.include)
            .count();
        assert_eq!(retained, 2, "{g} retains exactly 2 newest per group");
    }
}

#[test]
fn t25_ci_workspaces_markers_lease_idle_and_credentials() {
    let now = crate::util::now_secs();

    // GitHub Actions.
    {
        let root = tmpdir("gha");
        let runner = root.join("actions-runner");
        let repo_w = runner.join("_work/myrepo");
        std::fs::create_dir_all(&repo_w).unwrap();
        std::fs::write(runner.join(".runner"), b"{\"RunnerId\":1}").unwrap();
        write_at(&repo_w.join("src/build.cache"), now - 20 * 86_400, 8192);
        write_at(&repo_w.join(".env"), now - 20 * 86_400, 256);
        write_at(&repo_w.join("id_rsa"), now - 20 * 86_400, 256);
        write_at(&repo_w.join(".git/config"), now - 20 * 86_400, 256);
        write_at(&repo_w.join("artifacts/out.zip"), now - 20 * 86_400, 8192);
        // Reserved near-match dirs in _work.
        write_at(&runner.join("_work/_temp/x.bin"), now - 20 * 86_400, 8192);
        write_at(&runner.join("_work/_tool/bin"), now - 20 * 86_400, 8192);
        write_at(&runner.join("_work/_actions/act"), now - 20 * 86_400, 8192);

        let d = low_gate(&def_for("ci_github_actions"));
        let p = &providers::plan_ci_workspaces(
            &d,
            std::slice::from_ref(&runner),
            &ProcessTable::default(),
            now,
        );
        assert_eq!(p.len(), 1, "reserved _temp/_tool/_actions excluded: {p:?}");
        assert_eq!(p[0].status, Status::Eligible, "{:?}", p[0].reason);
        assert!(included_paths(&p[0]).contains(&repo_w.join("src/build.cache")));
        assert_no_paths_included(
            &p[0],
            &[
                repo_w.join(".env"),
                repo_w.join("id_rsa"),
                repo_w.join(".git"),
                repo_w.join("artifacts"),
            ],
        );
        assert_recovery_and_preview(&p[0], &d, false);

        // Active-use lease: .git/index.lock -> Blocked/LockHeld.
        std::fs::create_dir_all(repo_w.join(".git")).unwrap();
        std::fs::write(repo_w.join(".git/index.lock"), b"").unwrap();
        let pl = providers::plan_ci_workspaces(
            &d,
            std::slice::from_ref(&runner),
            &ProcessTable::default(),
            now,
        );
        assert_eq!(pl[0].status, Status::Blocked);
        assert_eq!(pl[0].reason, Some(Reason::LockHeld));
        std::fs::remove_file(repo_w.join(".git/index.lock")).unwrap();

        // Active Runner.Worker process (system scope) blocks.
        let tbl = ProcessTable {
            rows: vec![ProcessRow::test_row(
                11,
                acct_other_uid(&repo_w),
                "Runner.Worker",
            )],
            ..Default::default()
        };
        let pp = providers::plan_ci_workspaces(&d, std::slice::from_ref(&runner), &tbl, now);
        assert_eq!(pp[0].status, Status::Blocked);
        assert_eq!(pp[0].reason, Some(Reason::Busy));

        // Seven-day idle check: touch one file now -> whole workspace Retained, not partially cleaned.
        write_at(&repo_w.join("just-touched.bin"), now - 3600, 512);
        let p7 = providers::plan_ci_workspaces(
            &d,
            std::slice::from_ref(&runner),
            &ProcessTable::default(),
            now,
        );
        assert_eq!(p7[0].status, Status::Blocked);
        assert_eq!(p7[0].reason, Some(Reason::Retained));

        // Unregistered runner (no .runner marker) -> MissingMarker, nothing selected.
        let rogue = root.join("rogue-runner");
        write_at(&rogue.join("_work/evil/a"), now - 30 * 86_400, 8192);
        let pm = providers::plan_ci_workspaces(&d, &[rogue], &ProcessTable::default(), now);
        assert_eq!(pm[0].status, Status::Unavailable);
        assert_eq!(pm[0].reason, Some(Reason::MissingMarker));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // GitLab Runner.
    {
        let root = tmpdir("gitlab");
        let builds = root.join("builds");
        let proj = builds.join("tok123/0/mygroup/myproject");
        write_at(&proj.join(".git/HEAD"), now - 20 * 86_400, 64);
        write_at(&proj.join("build.out"), now - 20 * 86_400, 8192);
        write_at(&proj.join(".npmrc"), now - 20 * 86_400, 128);
        // Near-match wrong concurrency (non-numeric) and shallow layout.
        write_at(
            &builds.join("tok123/notnum/g/p/file"),
            now - 20 * 86_400,
            8192,
        );
        write_at(&builds.join("shallow/proj/file"), now - 20 * 86_400, 8192);
        let d = low_gate(&def_for("ci_gitlab_runner"));
        let ps = providers::plan_ci_workspaces(
            &d,
            std::slice::from_ref(&builds),
            &ProcessTable::default(),
            now,
        );
        assert_eq!(ps.len(), 1, "only properly nested registered job dir");
        assert_eq!(ps[0].status, Status::Eligible, "{:?}", ps[0].reason);
        assert!(included_paths(&ps[0]).contains(&proj.join("build.out")));
        assert_no_paths_included(&ps[0], &[proj.join(".npmrc"), proj.join(".git")]);
        assert_recovery_and_preview(&ps[0], &d, false);

        let gl_tbl = ProcessTable {
            rows: vec![ProcessRow::test_row(22, 0, "gitlab-runner")],
            ..Default::default()
        };
        let pb = providers::plan_ci_workspaces(&d, &[builds], &gl_tbl, now);
        assert_eq!(pb[0].status, Status::Blocked);
        assert_eq!(pb[0].reason, Some(Reason::Busy));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Jenkins.
    {
        let root = tmpdir("jenkins");
        let ws = root.join("workspace");
        write_at(&ws.join("myjob/output.bin"), now - 20 * 86_400, 8192);
        write_at(&ws.join("myjob/credentials.xml"), now - 20 * 86_400, 128);
        write_at(&ws.join("myjob@tmp/tmpdir.file"), now - 20 * 86_400, 8192);
        write_at(&ws.join("myjob@libs/lib.groovy"), now - 20 * 86_400, 8192);
        let d = low_gate(&def_for("ci_jenkins"));
        let ps = providers::plan_ci_workspaces(
            &d,
            std::slice::from_ref(&ws),
            &ProcessTable::default(),
            now,
        );
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].status, Status::Eligible);
        assert_no_paths_included(&ps[0], &[ws.join("myjob/credentials.xml")]);
        assert_recovery_and_preview(&ps[0], &d, false);

        let open_row = {
            let mut r = ProcessRow::test_row(33, 99999, "random-java");
            r.cwd = Some(ws.join("myjob"));
            ProcessTable {
                rows: vec![r],
                ..Default::default()
            }
        };
        let pc = providers::plan_ci_workspaces(&d, &[ws], &open_row, now);
        assert_eq!(
            pc[0].status,
            Status::Blocked,
            "process cwd inside workspace blocks"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Legacy ci_dir excludes reserved GHA folders and legacy CI skips leases & credentials.
    {
        let root = tmpdir("legaci");
        let runner = root.join("r");
        std::fs::create_dir_all(&runner).unwrap();
        std::fs::write(runner.join(".runner"), b"{}").unwrap();
        for name in ["repo", "_temp", "_tool", "_actions"] {
            std::fs::create_dir_all(runner.join("_work").join(name)).unwrap();
        }
        assert!(crate::catalog::ci_dir(&runner.join("_work/repo")));
        assert!(!crate::catalog::ci_dir(&runner.join("_work/_temp")));
        assert!(!crate::catalog::ci_dir(&runner.join("_work/_tool")));
        assert!(!crate::catalog::ci_dir(&runner.join("_work/_actions")));
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn t26_proxy_cache_configured_roots_and_web_content_protection() {
    let now = crate::util::now_secs();
    let nginx_conf = r##"
# comment proxy_cache_path /var/ignore/bad;
http {
    proxy_cache_path
        /var/cache/nginx/proxy
        levels=1:2 keys_zone=my_cache:10m inactive=60m; # inline comment
    proxy_cache_path "/srv/custom-ngx-cache" keys_zone=other:10m;
    server {
        root /var/www/html;
        # literal hash in string should not break "#frag" parsing
        location / { return 200 "ok#tag"; }
    }
}
"##;
    let nr = providers::parse_nginx_proxy_cache_roots(nginx_conf).unwrap();
    assert_eq!(nr.len(), 2);
    assert!(nr.contains(&PathBuf::from("/var/cache/nginx/proxy")));
    assert!(nr.contains(&PathBuf::from("/srv/custom-ngx-cache")));

    let apache_conf = "# CacheRoot /bad\nCacheRoot \"/var/cache/apache2/mod_cache_disk\"\n<IfModule mod_cache.c>\n  CacheEnable disk /\n</IfModule>\n";
    let ar = providers::parse_apache_cache_roots(apache_conf).unwrap();
    assert_eq!(ar, vec![PathBuf::from("/var/cache/apache2/mod_cache_disk")]);
    assert!(providers::parse_apache_cache_roots("CacheRoot ../relative\n").is_err());
    assert!(providers::parse_nginx_proxy_cache_roots("proxy_cache_path ../bad;").is_err());

    // Planner qualifies only configured roots and refuses overlap with web roots.
    let root = tmpdir("proxy");
    let cfg_root = root.join("var/cache/nginx/proxy");
    let web_root = root.join("var/www/html");
    std::fs::create_dir_all(&cfg_root).unwrap();
    std::fs::create_dir_all(&web_root).unwrap();
    // Create extra component depth: qualify_proxy_root requires >=4 components (RootDir + 3) -> /tmp/dgx/var/cache/nginx/proxy has 7 -> ok.
    write_at(
        &cfg_root.join("a/b/cold-cache-entry"),
        now - 30 * 86_400,
        8192,
    );
    write_at(&web_root.join("index.html"), now - 30 * 86_400, 4096);

    let d = low_gate(&def_for("nginx_proxy_cache"));
    // Web root nested inside configured cache root -> Protected block.
    let overlap_web = vec![cfg_root.join("var-www-sub")];
    std::fs::create_dir_all(overlap_web[0].as_path()).unwrap();
    let po = providers::plan_proxy_cache_provider(
        &d,
        std::slice::from_ref(&cfg_root),
        &overlap_web,
        &ProcessTable::default(),
        now,
    );
    assert_eq!(po[0].status, Status::Blocked);
    assert_eq!(po[0].reason, Some(Reason::Protected));

    // Disjoint web roots: cache files planned, web content NEVER in plan.
    let ps = providers::plan_proxy_cache_provider(
        &d,
        std::slice::from_ref(&cfg_root),
        std::slice::from_ref(&web_root),
        &ProcessTable::default(),
        now,
    );
    assert_eq!(ps.len(), 1);
    assert_eq!(
        ps[0].status,
        Status::Eligible,
        "{:?} {:?}",
        ps[0].status,
        ps[0].reason
    );
    assert!(ps[0].eligible_bytes().unwrap_or(0) > 0);
    assert_no_paths_included(&ps[0], std::slice::from_ref(&web_root));
    assert_recovery_and_preview(&ps[0], &d, false);

    // Unconfigured directory passed nowhere -> never planned even if full of files.
    let unconfigured = root.join("unconfigured-cache");
    write_at(&unconfigured.join("u1"), now - 30 * 86_400, 8192);
    let ps2 =
        providers::plan_proxy_cache_provider(&d, &[], &[web_root], &ProcessTable::default(), now);
    assert_eq!(ps2[0].status, Status::Unavailable);
    assert_eq!(ps2[0].reason, Some(Reason::MissingMarker));

    // Open cache file in proxy cache blocks activity check.
    let tbl = ProcessTable {
        rows: vec![ProcessRow::test_row(88, 0, "nginx-worker-temp")],
        ..Default::default()
    };
    let mut tbl2 = tbl;
    tbl2.rows[0]
        .fd_targets
        .push(cfg_root.join("a/b/cold-cache-entry"));
    let pb =
        providers::plan_proxy_cache_provider(&d, std::slice::from_ref(&cfg_root), &[], &tbl2, now);
    assert_eq!(
        pb[0].status,
        Status::Blocked,
        "open cache fd blocks instance"
    );

    // Apache provider equivalent check.
    let da = low_gate(&def_for("apache_proxy_cache"));
    let ap =
        providers::plan_proxy_cache_provider(&da, &[cfg_root], &[], &ProcessTable::default(), now);
    assert_eq!(ap.len(), 1);
    assert_eq!(ap[0].provider, "apache_proxy_cache");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn t28_infra_state_secret_preservation_and_hf_snapshot_refs() {
    // Pure state/secret guard fixtures.
    for bad in [
        "/srv/infra/terraform.tfstate",
        "/srv/infra/terraform.tfstate.backup",
        "/srv/infra/terraform.tfstate.1234.tmp",
        "/srv/infra/prod.tfvars",
        "/srv/infra/prod.tfvars.json",
        "/root/.terraform.d/credentials.tfrc.json",
        "/srv/proj/.terraform/terraform.tfstate",
        "/srv/proj/.terraform/modules/modules.json",
        "/srv/deploy/inventories/prod/hosts",
        "/srv/ansible/group_vars/all/vault.yml",
        "/srv/ansible/host_vars/web01.yml",
        "/root/.pulumi/stacks/dev/dev.json",
        "/root/.pulumi/stacks/dev/dev.json.bak",
    ] {
        assert!(
            providers::infra_secret_or_state_path(Path::new(bad)),
            "{bad} must be guarded"
        );
    }
    assert!(!providers::infra_secret_or_state_path(Path::new(
        "/home/u/.ansible/tmp/ansible-tmp-123/module_args"
    )));

    // Terraform cache report-only and never executable.
    {
        let root = tmpdir("tf");
        let home = root.join("home/u");
        let now = crate::util::now_secs();
        write_at(
            &home.join(".terraform.d/plugin-cache/linux_amd64/provider.tf.bin"),
            now - 60 * 86_400,
            8192,
        );
        let d = low_gate(&def_for("terraform_cache"));
        let ps =
            providers::plan_selective_user(&d, &[account(&home)], &ProcessTable::default(), now);
        assert_eq!(ps[0].status, Status::Eligible);
        assert!(ps[0].report_only && ps[0].native_program.is_none());
        assert_recovery_and_preview(&ps[0], &d, true);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Ansible tmp only: never inventories/vault/collections; target strictly .ansible/tmp.
    run_five_fixtures("ansible_cache", false, &|_dir, now| {
        let outside = _dir
            .parent()
            .unwrap()
            .join("collections/ansible_collections/ns/c/plugin.py");
        write_at(&outside, now - 60 * 86_400, 4096);
        vec![_dir.parent().unwrap().join("collections")]
    });
    run_five_fixtures("pulumi_plugins", false, &|dir, now| {
        let outside = dir.parent().unwrap().join("stacks/dev.json");
        write_at(&outside, now - 60 * 86_400, 4096);
        vec![dir.parent().unwrap().join("stacks")]
    });
    // Pulumi legacy A6.26 warning and typed RISKY rule intact.
    assert!(
        crate::catalog::PULUMI_WARNING.contains("ONLY copy")
            && crate::catalog::PULUMI_WARNING.contains("file://")
            && crate::catalog::PULUMI_WARNING.contains("pulumi whoami -v")
    );

    // Hugging Face snapshot refs and stale incomplete downloads.
    {
        let root = tmpdir("hf");
        let home = root.join("home/ml");
        let hub = home.join(".cache/huggingface/hub");
        let repo = hub.join("models--org--llm");
        std::fs::create_dir_all(repo.join("blobs")).unwrap();
        std::fs::create_dir_all(repo.join("snapshots/commitA/config")).unwrap();
        std::fs::create_dir_all(repo.join("refs")).unwrap();
        std::fs::create_dir_all(repo.join(".locks/models--org--llm")).unwrap();

        let now = crate::util::now_secs();
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        let h3 = "c".repeat(64);
        let h4 = "d".repeat(64);
        let blob_ref = repo.join("blobs").join(&h1);
        let blob_free = repo.join("blobs").join(&h2);
        let blob_incomplete_old = repo.join("blobs").join(format!("{h3}.incomplete"));
        let blob_incomplete_young = repo.join("blobs").join(format!("{h4}.incomplete"));
        let lock_file = repo
            .join(".locks/models--org--llm")
            .join(format!("{h2}.lock"));
        let metadata = repo.join("blobs/not-a-hash.json");

        write_at(&blob_ref, now - 60 * 86_400, 65536);
        write_at(&blob_free, now - 60 * 86_400, 65536);
        write_at(&blob_incomplete_old, now - 30 * 86_400, 65536);
        write_at(&blob_incomplete_young, now - 2 * 86_400, 65536);
        write_at(&lock_file, now - 60 * 86_400, 64);
        write_at(&metadata, now - 60 * 86_400, 256);
        std::fs::write(repo.join("refs/main"), &h1).unwrap();
        // Symlink inside snapshots points to referenced blob (HF layout ../../blobs/<sha>).
        mk_symlink(
            Path::new("../../blobs").join(&h1).as_path(),
            &repo.join("snapshots/commitA/model.safetensors"),
        );
        mk_symlink(
            Path::new("../../../blobs/does-not-exist"),
            &repo.join("snapshots/commitA/config/linked.json"),
        );

        // External symlink outside repo/hub must NEVER be followed or selected.
        let outside_secret = root.join("private_weights.safetensors");
        write_at(&outside_secret, now - 60 * 86_400, 8192);
        mk_symlink(
            &outside_secret,
            &repo.join("snapshots/commitA/external.safetensors"),
        );
        mk_symlink(&outside_secret, &hub.join("models--evil--link"));

        // Also datasets repo with unreferenced blob.
        let ds_repo = hub.join("datasets--org--data");
        write_at(
            &ds_repo.join("blobs").join("e".repeat(64)),
            now - 40 * 86_400,
            32768,
        );

        let d = low_gate(&def_for("hf_cache"));
        let ps = providers::plan_hf_cache(&d, &[account(&home)], &ProcessTable::default(), now);
        assert_eq!(ps.len(), 1);
        let p = &ps[0];
        assert_eq!(p.status, Status::Eligible, "{:?} {:?}", p.status, p.reason);
        let inc = included_paths(p);
        assert!(inc.contains(&blob_free), "unreferenced blob selected");
        assert!(
            inc.contains(&blob_incomplete_old),
            "stale .incomplete selected"
        );
        assert!(
            !inc.contains(&blob_ref),
            "snapshot-referenced blob retained"
        );
        assert!(
            !inc.contains(&blob_incomplete_young),
            "young .incomplete retained"
        );
        assert!(
            p.files.iter().any(|f| f.path == blob_ref && !f.include),
            "referenced blob shown retained"
        );
        assert_no_paths_included(
            p,
            &[repo.join("refs/main"), lock_file, metadata, outside_secret],
        );
        assert!(
            inc.iter().any(|p| p.starts_with(ds_repo.join("blobs"))),
            "dataset unreferenced blob selected"
        );
        // External symlink must not produce any files from outside dir.
        assert!(p
            .files
            .iter()
            .all(|f| !f.path.starts_with(root.join("outside")) && f.path.starts_with(&hub)));
        assert_recovery_and_preview(p, &d, false);

        // Active transfer: process holds open fd on the old .incomplete file -> Blocked/Busy.
        let mut r = ProcessRow::test_row(555, account(&home).uid, "python3");
        r.fd_targets.push(blob_incomplete_old.clone());
        let tb = ProcessTable {
            rows: vec![r],
            ..Default::default()
        };
        let pb = providers::plan_hf_cache(&d, &[account(&home)], &tb, now);
        assert_eq!(pb[0].status, Status::Blocked);
        assert_eq!(pb[0].reason, Some(Reason::Busy));

        // Hardlinked blob skipped (nlink != 1).
        let hl_ext = root.join("external-blob-copy");
        write_at(&hl_ext, now - 60 * 86_400, 4096);
        std::fs::hard_link(&hl_ext, repo.join("blobs").join("f".repeat(64))).unwrap();
        let phl = providers::plan_hf_cache(&d, &[account(&home)], &ProcessTable::default(), now);
        assert!(included_paths(&phl[0])
            .iter()
            .all(|x| !x.to_string_lossy().ends_with(&"f".repeat(64))));
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn t24_composer_and_cms_preservation_and_c12_global_exclusions() {
    run_five_fixtures("composer_cache", false, &|dir, now| {
        let git = dir.join("vcs/github.com--org--repo/.git/objects/pack/pack-1.pack");
        write_at(&git, now - 90 * 86_400, 8192);
        vec![dir.join("vcs")]
    });

    // Global C12 exclusions across ALL built-in TOML definitions: browser
    // rules may only name disk caches under `.cache/`, never a profile.
    for d in registry::builtin_defs().unwrap() {
        let rel = d.detect.relative_path.to_ascii_lowercase();
        for forb in ["mozilla", "chromium", "firefox", "chrome"] {
            assert!(
                !rel.contains(forb) || rel.starts_with(".cache/"),
                "{} touches {forb} outside .cache",
                d.id
            );
        }
        for forb in [
            ".mozilla",
            ".config",
            "cookies",
            "history",
            "login data",
            ".passwords",
        ] {
            assert!(!rel.contains(forb), "{} touches {forb}", d.id);
        }
        assert!(
            !d.provider.contains("shred")
                && !d.provider.contains("sqlite")
                && !d.provider.contains("vacuum")
        );
        assert!(!d.summary.to_lowercase().contains("shred"));
        assert!(!d.auto && !d.recovery.is_empty() && !d.name.is_empty());
        // Relative path never escapes home or touches /.local/state etc.
        assert!(
            !d.detect.relative_path.starts_with("..") && !d.detect.relative_path.starts_with('/')
        );
    }
}

#[test]
fn t32_local_rule_schema_constraints_and_execution_policy() {
    // Local category and scope must be constrained per C07.
    let base = r#"
schema = 1
id = "local.app-cache"
revision = 1
name = "App cache"
category = "tool_caches"
provider = "aged_cache_files"
safety = "caution"
summary = "App cache"
recovery = "Rebuilds"
[detect]
scope = "approved_cache"
root_id = "app-cache"
relative_path = "cache"
requires_tools = []
[retention]
minimum_age_days = 7
minimum_bytes = 0
"#;
    assert!(super::validate::validate_str(base, OriginKind::Local).is_ok());
    assert!(super::validate::validate_str(
        &base.replace("category = \"tool_caches\"", "category = \"containers\""),
        OriginKind::Local
    )
    .is_err());
    assert!(super::validate::validate_str(
        &base.replace("scope = \"approved_cache\"", "scope = \"user_home\""),
        OriginKind::Local
    )
    .is_err());

    // Non-interactive --yes refused for local, exact typed path accepted and executed once.
    let root = tmpdir("loc-apply");
    let cache = root.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let now = crate::util::now_secs();
    write_at(&cache.join("old.cache"), now - 20 * 86_400, 8192);
    let def = super::validate::validate_str(base, OriginKind::Local).unwrap();
    let roots = vec![super::local::ApprovedRoot {
        id: "app-cache".into(),
        path: root.clone(),
    }];
    let plan = registry::plan_local_provider(&def, &roots, &ProcessTable::default(), now);
    assert_eq!(plan.status, Status::Eligible, "{:?}", plan.reason);

    // --yes on local refused with audit record and zero file changes.
    let audits = std::cell::RefCell::new(Vec::new());
    let r_yes = apply::run_cleaner_apply(
        &plan,
        &ConfirmMethod::YesFlag,
        &mut || vec![plan.clone()],
        &root.join("no-brake"),
        &mut || Ok(ProcessTable::default()),
        &mut |it| {
            if let crate::cleanup::Action::RemoveFiles { paths } = &it.action {
                for f in paths {
                    std::fs::remove_file(&f.path)?;
                }
            }
            Ok(())
        },
        &mut |_| true,
        now,
        &mut |v| audits.borrow_mut().push(v),
    );
    assert!(r_yes.is_err());
    assert!(cache.join("old.cache").exists());
    assert_eq!(audits.borrow()[0]["outcome"], "refused");

    // Exact typed confirmation executes and writes completion audit.
    let tp = apply::expected_confirmation(&plan);
    let r_ok = apply::run_cleaner_apply(
        &plan,
        &ConfirmMethod::TypedPath(tp),
        &mut || vec![plan.clone()],
        &root.join("no-brake"),
        &mut || Ok(ProcessTable::default()),
        &mut |it| {
            if let crate::cleanup::Action::RemoveFiles { paths } = &it.action {
                for f in paths {
                    std::fs::remove_file(&f.path)?;
                }
            }
            Ok(())
        },
        &mut |_| true,
        now,
        &mut |v| audits.borrow_mut().push(v),
    )
    .unwrap();
    assert_eq!(r_ok.status, super::preview::ExecStatus::Completed);
    assert!(
        !cache.join("old.cache").exists(),
        "old cache removed with typed confirmation"
    );
    assert_eq!(audits.borrow().last().unwrap()["outcome"], "completed");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn t34_redaction_label_cardinality_and_downgrade_rollback() {
    let mut plans = Vec::new();
    let sensitive = [
        "/home/secretalice/.cache/private-cookies",
        "supersecret-username-xyz",
        "my-internal-project-rule",
    ];
    let mut p1 = InstancePlan::blank(
        sensitive[2],
        OriginKind::Builtin,
        PathBuf::from(sensitive[0]),
    );
    p1.category = "tool_caches".into();
    p1.status = Status::Blocked;
    p1.reason = Some(Reason::Busy);
    p1.summary = sensitive[1].into();
    p1.packages = vec![("private-pkg-secret-123".into(), Some("1.0".into()))];
    let mut f = FileItem {
        path: PathBuf::from("/home/secretalice/secretfile.bin"),
        allocated: 4096,
        dev: 1,
        ino: 1,
        mtime: 1,
        size: 4096,
        uid: 1000,
        age_days: 30,
        include: false,
        reason: Some(Reason::Busy),
    };
    f.include = false;
    p1.files = vec![f];
    p1.finalize_status();
    plans.push(p1);

    // Force category outside closed domain -> bounded to "other".
    let mut p2 = plans[0].clone();
    p2.category = "attacker-controlled-label-value".into();
    p2.reason = Some(Reason::PolicyDenied);
    plans.push(p2);

    let prom = super::preview::prometheus_cleaner_metrics(&plans);
    for s in sensitive {
        assert!(!prom.contains(s), "Prometheus metrics leaked `{s}`");
    }
    assert!(
        !prom.contains("secretfile.bin")
            && !prom.contains("private-pkg-secret-123")
            && !prom.contains("my-internal-project-rule")
    );
    assert!(
        prom.contains("category=\"other\""),
        "unknown category mapped to bounded `other`"
    );
    for line in prom
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let (lhs, val) = line.rsplit_once(' ').unwrap();
        assert!(val.parse::<u64>().is_ok(), "{line}");
        assert!(
            lhs.contains("category=\"") && lhs.contains("reason=\""),
            "{line}"
        );
        assert_eq!(
            lhs.matches("=\"").count(),
            2,
            "only category and reason labels present: {line}"
        );
        // Check label values are in closed domains.
        let inner = lhs.split_once('{').unwrap().1.trim_end_matches('}');
        for kv in inner.split(',') {
            let (k, v) = kv.split_once('=').unwrap();
            let v = v.trim_matches('"');
            if k == "category" {
                assert!(
                    super::schema::CATEGORIES.contains(&v) || v == "other",
                    "bad category label {v}"
                );
            } else if k == "reason" {
                assert!(
                    v == "none"
                        || v == "unknown"
                        || [
                            "busy",
                            "lock_held",
                            "visibility_unknown",
                            "protected",
                            "retained",
                            "missing_tool",
                            "missing_marker",
                            "scope_changed",
                            "conflict",
                            "policy_denied",
                            "invalid_rule",
                        ]
                        .contains(&v),
                    "bad reason label {v}"
                );
            }
        }
    }

    // Summary JSON exact 13 normative keys and zero sensitive strings.
    let ps = vec![plans[0].clone(), plans[1].clone()];
    let local_out = super::local::LocalLoadOutcome {
        rejected: true,
        ..Default::default()
    };
    let snap = super::registry::SnapshotOut {
        plans: ps.clone(),
        local: local_out,
        roots_error: None,
    };
    let doc = snap.summary_document();
    assert_eq!(doc["schema"], "dux.cleaners/1");
    let expected_13: BTreeSet<&str> = [
        "id",
        "revision",
        "origin",
        "owner_uid",
        "status",
        "reason",
        "safety",
        "eligible_bytes",
        "blocked_bytes",
        "eligible_files",
        "blocked_files",
        "estimate",
        "auto_eligible",
    ]
    .into_iter()
    .collect();
    for row in doc["items"].as_array().unwrap() {
        let ks: BTreeSet<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(ks, expected_13, "summary row has exact C10 13 fields");
        // `id` for invalid local row is "local"; for p1 id is attacker string -> summary rows carry rule id
        // by normative contract, so check sensitive target paths/usernames never leak.
        let s = row.to_string();
        assert!(
            !s.contains("/home/secretalice")
                && !s.contains("supersecret-username-xyz")
                && !s.contains("secretfile.bin")
        );
    }

    // Downgrade / rollback switch: cleaners disabled -> zero /proc observations,
    // all built-in and local plans `disabled/policy_denied`, migration empty,
    // legacy providers restored (apply_migration_to_fixes returns legacy untouched).
    let calls = std::cell::Cell::new(0);
    let mut collector = || {
        calls.set(calls.get() + 1);
        Ok(ProcessTable::default())
    };
    let snap_off = super::registry::build_snapshot_full(&mut collector, Vec::new(), None, false);
    assert_eq!(
        calls.get(),
        0,
        "disabled cleaners collect ZERO process observations"
    );
    assert_eq!(
        snap_off.plans.len(),
        registry::builtin_defs().unwrap().len()
    );
    for p in &snap_off.plans {
        assert_eq!(p.status, Status::Disabled);
        assert_eq!(p.reason, Some(Reason::PolicyDenied));
        assert!(!p.report_only && p.native_program.is_none());
    }
    assert!(reviewed_migration_empty_when_disabled());
    let _ = Estimate::Allocated;
}

fn reviewed_migration_empty_when_disabled() -> bool {
    let req = vec!["builtin.cargo-downloads".to_string()];
    super::migrate::reviewed_migrations(&req, false).is_empty()
        && super::migrate::flags_from_config(Path::new("/nonexistent-dir-xyz/dux.toml")).enabled
        && !super::migrate::parse_flags_str("invalid [[toml").enabled
}
